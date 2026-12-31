//! Sends requests to the passthrough filesystem or to a CephFS broker.
//!
//! A directory near the top of the share that holds a broker's socket is
//! replaced by that broker's CephFS tree. The guest never sees the directory
//! itself. Ids from CephFS have the top bit set, then 15 bits of mount index,
//! then the broker's own id. In a file handle, the first of those bits says
//! that the file was opened for appending.
//!
//! There can be a second passthrough filesystem, for the container's volumes. It
//! works as the container's user, while the first one serves the container's
//! image as root. The bit below the top one marks its inodes.

use crate::ids::Ids;
use crate::job::{self, Job, Switched};
use cephfs_proto::client::{read_offset, Client};
use cephfs_proto::{self as proto, sock, MountFlags, Reply, Request, SOCKET_NAME};
use log::{error, info};
use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{File, OpenOptions as FileOptions};
use std::io::{Error, Result};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt, OpenOptionsExt};
use std::os::unix::io::AsRawFd;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, RwLock};
use std::thread;
use std::time::Duration;
use virtiofsd::filename::{FileName, LookupName};
use virtiofsd::filesystem::*;
use virtiofsd::fuse;
use virtiofsd::soft_idmap::Id;

const CEPH: u64 = 1 << 63;
const VOLUME: u64 = 1 << 62;
/// The flags of a volume's mount. Everything found in the volume inherits them.
const NOSUID: u64 = 1 << 61;
const NODEV: u64 = 1 << 60;
const NOEXEC: u64 = 1 << 59;
const VOLUME_BITS: u64 = VOLUME | NOSUID | NODEV | NOEXEC;
const INDEX_SHIFT: u32 = 48;
const LOCAL: u64 = (1 << INDEX_SHIFT) - 1;
const APPEND: u64 = 1 << (INDEX_SHIFT - 1);
const MAX_MOUNTS: usize = 1 << 15;
/// Kata puts volumes one level below the share, or two with runtime-rs.
const MAX_DEPTH: usize = 2;
/// The directory that runtime-rs puts them in.
const PASSTHROUGH: &CStr = c"passthrough";

struct Ceph {
    client: Client,
    /// Identifies the socket, so a new broker at the same path is noticed.
    socket: (u64, u64),
    tag: u64,
    timeout: Duration,
    ids: Arc<Ids>,
}

#[derive(Clone)]
struct Place {
    path: PathBuf,
    depth: usize,
}

impl Place {
    fn child(&self, name: &[u8]) -> Place {
        Place { path: self.path.join(OsStr::from_bytes(name)), depth: self.depth + 1 }
    }
}

struct Shallow {
    place: Place,
    refs: u64,
}

pub struct Mux<F> {
    inner: F,
    /// For everything but the image, if the container has a user of its own.
    volumes: Option<(F, Job)>,
    root: PathBuf,
    read_only: bool,
    announce: bool,
    /// Without this, xattr calls get ENOSYS everywhere. The guest then stops
    /// asking for security.capability before every write, but it does so for the
    /// whole device, so CephFS cannot differ from the other mounts.
    xattr: bool,
    submounts: AtomicBool,
    ids: Arc<Ids>,
    mounts: RwLock<Vec<Arc<Ceph>>>,
    /// Passthrough directories whose children may be placeholders. The guest can
    /// guess ids, so this must never lag behind `inner`: hold it for writing
    /// while `inner` adds or drops one of these, and for reading while `inner`
    /// looks up a name anywhere else.
    shallow: RwLock<HashMap<u64, Shallow>>,
}

pub enum Entries<I> {
    Inner(I),
    Ceph(std::vec::IntoIter<(CString, proto::Dirent)>, Option<(CString, proto::Dirent)>),
}

impl<I: DirectoryIterator> DirectoryIterator for Entries<I> {
    fn next(&mut self) -> Option<DirEntry<'_>> {
        match self {
            Entries::Inner(i) => i.next(),
            Entries::Ceph(rest, current) => {
                *current = rest.next();
                current.as_ref().map(|(name, d)| DirEntry {
                    ino: d.ino,
                    offset: d.off,
                    type_: d.kind,
                    name,
                })
            }
        }
    }
}

fn err<T>(errno: i32) -> Result<T> {
    Err(Error::from_raw_os_error(errno))
}

fn unexpected<T>() -> Result<T> {
    error!("unexpected reply from CephFS broker");
    err(libc::EIO)
}

fn is_ceph(id: u64) -> bool {
    id & CEPH != 0
}

/// The broker's id for a file handle.
fn file(handle: u64) -> u64 {
    handle & LOCAL & !APPEND
}

/// The flags for a volume, or something in it.
fn flags(id: u64) -> MountFlags {
    let volume = |bit| !is_ceph(id) && id & VOLUME != 0 && id & bit != 0;
    MountFlags { nosuid: volume(NOSUID), nodev: volume(NODEV), noexec: volume(NOEXEC) }
}

fn shown(mut attr: fuse::Attr, id: u64) -> fuse::Attr {
    attr.mode = flags(id).mode(attr.mode);
    attr.rdev = flags(id).rdev(attr.rdev);
    attr
}

fn tagged(mut entry: Entry, volume: u64) -> Entry {
    entry.inode |= volume;
    entry.attr = shown(entry.attr, volume);
    entry
}

/// Whether something near the top of the share is a volume, and not the
/// directory with the container's image or on the way to it.
fn is_volume(root: &Path, place: &Place, job: &Job) -> bool {
    let above = root.join(OsStr::from_bytes(PASSTHROUGH.to_bytes()));
    let parent = place.path.parent();
    (parent == Some(root) && place.path != above || parent == Some(&above))
        && !place.path.ends_with(&job.container)
}

fn index(id: u64) -> usize {
    ((id & !CEPH) >> INDEX_SHIFT) as usize
}

fn bytes(name: &CStr) -> Vec<u8> {
    name.to_bytes().to_vec()
}

/// The socket's identity if `dir` is a placeholder prepared by the host.
fn find_socket(dir: &Path) -> Option<(u64, u64)> {
    let sock = std::fs::symlink_metadata(dir.join(SOCKET_NAME)).ok()?;
    let meta = std::fs::symlink_metadata(dir).ok()?;
    let me = unsafe { libc::geteuid() };
    let ours = |uid| uid == 0 || uid == me;
    // A user in the guest cannot make one of these. Root in the guest can, but
    // nothing on the host listens on a socket made through the share, so all
    // that gets them is an error.
    let trusted = meta.is_dir() && ours(meta.uid()) && meta.mode() & 0o022 == 0 && ours(sock.uid());
    (trusted && sock.file_type().is_socket()).then(|| (sock.dev(), sock.ino()))
}

/// Connect through the directory itself. Kata's paths are too long for a
/// socket address, so this needs a working directory, on a thread of its own.
fn connect(dir: &Path) -> Result<Client> {
    let dir: File = FileOptions::new()
        .read(true)
        .custom_flags(libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC)
        .open(dir)?;
    let work = move || -> Result<Client> {
        if unsafe { libc::unshare(libc::CLONE_FS) } < 0 || unsafe { libc::fchdir(dir.as_raw_fd()) } < 0 {
            return Err(Error::last_os_error());
        }
        Client::new(sock::connect(SOCKET_NAME.as_bytes())?)
    };
    thread::Builder::new().spawn(work)?.join().unwrap_or_else(|_| err(libc::EIO))
}

impl Ceph {
    fn id(&self, local: u64) -> Result<u64> {
        if local & !LOCAL != 0 {
            return unexpected();
        }
        Ok(self.tag | local)
    }

    fn attr(&self, a: proto::Attr) -> Result<fuse::Attr> {
        Ok(fuse::Attr {
            ino: a.ino,
            size: a.size,
            blocks: a.blocks,
            atime: a.atime.sec as u64,
            mtime: a.mtime.sec as u64,
            ctime: a.ctime.sec as u64,
            atimensec: a.atime.nsec,
            mtimensec: a.mtime.nsec,
            ctimensec: a.ctime.nsec,
            mode: a.mode,
            nlink: a.nlink,
            uid: self.ids.uid_to_guest(a.uid)?,
            gid: self.ids.gid_to_guest(self.ids.group(a.gid, &self.client.hello))?,
            rdev: a.rdev,
            blksize: a.blksize,
            flags: 0,
        })
    }

    fn make_entry(&self, node: u64, attr: proto::Attr) -> Result<Entry> {
        Ok(Entry {
            inode: self.id(node)?,
            generation: 0,
            attr: self.attr(attr)?,
            attr_timeout: self.timeout,
            entry_timeout: self.timeout,
        })
    }

    fn entry(&self, req: Request) -> Result<Entry> {
        match self.client.call(&req)? {
            Reply::Entry { node, attr } => self.make_entry(node, attr),
            _ => unexpected(),
        }
    }

    fn ok(&self, req: Request) -> Result<()> {
        match self.client.call(&req)? {
            Reply::Ok => Ok(()),
            _ => unexpected(),
        }
    }

    fn get_attr(&self, req: Request) -> Result<(fuse::Attr, Duration)> {
        match self.client.call(&req)? {
            Reply::Attr(a) => Ok((self.attr(a)?, self.timeout)),
            _ => unexpected(),
        }
    }

    fn handle(&self, req: Request) -> Result<u64> {
        match self.client.call(&req)? {
            Reply::Handle(h) => self.id(h),
            _ => unexpected(),
        }
    }

    /// The guest's handle and options for a file opened with `flags`.
    fn opened(&self, fh: u64, flags: u32) -> Result<(Option<u64>, OpenOptions)> {
        if fh & APPEND != 0 {
            return unexpected();
        }
        let (mut fh, mut options) = (self.id(fh)?, OpenOptions::empty());
        let flags = flags as i32;
        if self.client.hello.direct_io {
            options |= OpenOptions::DIRECT_IO;
        }
        if flags & libc::O_ACCMODE == libc::O_RDONLY {
            options |= OpenOptions::NOFLUSH;
        } else if flags & libc::O_APPEND != 0 {
            // Another machine may have moved the end of the file, so the guest
            // cannot know which page of its cache an append belongs in.
            options |= OpenOptions::DIRECT_IO;
            fh |= APPEND;
        }
        Ok((Some(fh), options))
    }
}

impl<F: FileSystem<Inode = u64, Handle = u64>> Mux<F> {
    pub fn new(inner: F, volumes: Option<(F, Job)>, root: PathBuf, read_only: bool, announce: bool, xattr: bool, ids: Ids) -> Self {
        Mux {
            inner,
            volumes,
            root,
            read_only,
            announce,
            xattr,
            submounts: AtomicBool::new(false),
            ids: Arc::new(ids),
            mounts: RwLock::default(),
            shallow: RwLock::default(),
        }
    }

    /// The passthrough filesystem that `inode` belongs to, and its id there.
    fn side(&self, inode: u64) -> Result<(&F, u64)> {
        if inode & VOLUME == 0 {
            return Ok((&self.inner, inode));
        }
        match &self.volumes {
            // Its root would be another way to the top of the share.
            Some((fs, _)) if inode & !VOLUME_BITS != ROOT_ID => Ok((fs, inode & !VOLUME_BITS)),
            _ => err(libc::ESTALE),
        }
    }

    /// As `side`, for requests that depend on who asks. In a volume that is the
    /// job's user, until the last part of the result is dropped.
    fn act(&self, ctx: &mut Context, inode: u64) -> Result<(&F, u64, Option<Switched>)> {
        let (fs, id) = self.side(inode)?;
        let switched = match &self.volumes {
            Some((_, job)) if inode & VOLUME != 0 => {
                let switched = job.switch(ctx.gid.into_inner())?;
                // For root, `fs` keeps the ids that the thread has.
                (ctx.uid, ctx.gid) = (0.into(), 0.into());
                Some(switched)
            }
            _ => None,
        };
        Ok((fs, id, switched))
    }

    /// As `act`, for requests that make something, which may name more groups.
    fn make(&self, ctx: &mut Context, ext: &mut Extensions, parent: u64) -> Result<(&F, u64, Option<Switched>)> {
        if parent & VOLUME != 0 {
            ext.sup_gids.clear();
        } else if !ext.sup_gids.is_empty() {
            // `inner` sets these, and leaves the thread with none.
            job::forget_groups();
        }
        self.act(ctx, parent)
    }

    fn ceph(&self, id: u64) -> Result<Arc<Ceph>> {
        match self.mounts.read().unwrap().get(index(id)) {
            Some(m) => Ok(m.clone()),
            None => err(libc::ESTALE),
        }
    }

    /// As `ceph`, for requests that change something.
    fn ceph_mut(&self, id: u64) -> Result<Arc<Ceph>> {
        if self.read_only {
            return err(libc::EROFS);
        }
        self.ceph(id)
    }

    /// The mount two ids share, or EXDEV.
    fn same(&self, a: u64, b: u64) -> Result<Arc<Ceph>> {
        if !is_ceph(a) || !is_ceph(b) || index(a) != index(b) {
            return err(libc::EXDEV);
        }
        self.ceph_mut(a)
    }

    fn xattr_enabled(&self) -> Result<()> {
        if self.xattr {
            Ok(())
        } else {
            err(libc::ENOSYS)
        }
    }

    fn reset(&self) {
        for m in self.mounts.read().unwrap().iter() {
            // A broker that has gone has nothing left to reset.
            let _ = m.client.call(&Request::Reset);
        }
    }

    fn attach(&self, dir: &Path, socket: (u64, u64)) -> Result<Arc<Ceph>> {
        let mut mounts = self.mounts.write().unwrap();
        if let Some(m) = mounts.iter().find(|m| m.socket == socket) {
            return Ok(m.clone());
        }
        if mounts.len() >= MAX_MOUNTS {
            return err(libc::ENFILE);
        }
        let client = connect(dir).map_err(|e| {
            error!("cannot reach the CephFS broker in {}: {e}", dir.display());
            Error::from_raw_os_error(libc::EIO)
        })?;
        info!("serving CephFS at {}", dir.display());
        let timeout = Duration::from_millis(client.hello.cache_timeout_ms.into());
        let tag = CEPH | (mounts.len() as u64) << INDEX_SHIFT;
        let mount = Arc::new(Ceph { client, socket, tag, timeout, ids: self.ids.clone() });
        mounts.push(mount.clone());
        Ok(mount)
    }

    /// Where a passthrough directory is, if placeholders may be below it.
    fn place(&self, inode: u64) -> Option<Place> {
        if inode == ROOT_ID {
            return Some(Place { path: self.root.clone(), depth: 0 });
        }
        self.shallow.read().unwrap().get(&inode).map(|s| s.place.clone())
    }

    /// Run `make`, which gives the guest a reference to a directory at `place`,
    /// and keep track of the directory if placeholders may be below it.
    fn track(&self, parent: u64, place: Place, make: impl FnOnce() -> Result<Entry>) -> Result<Entry> {
        let mut shallow = self.shallow.write().unwrap();
        if parent != ROOT_ID && !shallow.contains_key(&parent) {
            return err(libc::ESTALE);
        }
        let entry = make()?;
        if entry.attr.mode & libc::S_IFMT == libc::S_IFDIR && place.depth < MAX_DEPTH {
            shallow.entry(entry.inode).or_insert(Shallow { place, refs: 0 }).refs += 1;
        }
        Ok(entry)
    }

    fn lookup_inner(&self, ctx: Context, parent: u64, name: LookupName<'_>) -> Result<Entry> {
        if name.is_dot() || name.is_dotdot() {
            // Only for finding a file by its handle, which the share does not
            // support. It would also be a way around `shallow`.
            return if parent == ROOT_ID { self.inner.lookup(ctx, parent, name) } else { err(libc::ESTALE) };
        }
        if parent & VOLUME != 0 {
            let (mut ctx, volume) = (ctx, parent & VOLUME_BITS);
            let (fs, parent, _as) = self.act(&mut ctx, parent)?;
            return fs.lookup(ctx, parent, name).map(|e| tagged(e, volume));
        }
        let Some(place) = self.place(parent) else {
            let shallow = self.shallow.read().unwrap();
            if shallow.contains_key(&parent) {
                return err(libc::ESTALE);
            }
            return self.inner.lookup(ctx, parent, name);
        };
        let place = place.child(name.to_bytes());
        let path = place.path.clone();
        // Look before `inner` does, so that a placeholder never gets an id.
        if let Some(socket) = find_socket(&path) {
            return self.ceph_root(&path, socket);
        }
        let entry = match &self.volumes {
            Some((fs, job)) if is_volume(&self.root, &place, job) => self.volume(fs, job, ctx, &place, name)?,
            _ => self.track(parent, place, || self.inner.lookup(ctx, parent, name))?,
        };
        if entry.attr.mode & libc::S_IFMT == libc::S_IFDIR {
            // It may have been mounted since.
            if let Some(socket) = find_socket(&path) {
                self.forget_inner(ctx, entry.inode, 1);
                return self.ceph_root(&path, socket);
            }
        }
        Ok(entry)
    }

    /// Look up the top of a volume. The way there is only open to root.
    fn volume(&self, fs: &F, job: &Job, ctx: Context, place: &Place, name: LookupName<'_>) -> Result<Entry> {
        let entry = if place.depth == 1 {
            fs.lookup(ctx, ROOT_ID, name)
        } else {
            let above = LookupName::try_new(ROOT_ID, PASSTHROUGH.to_bytes_with_nul()).map_err(Error::other)?;
            let above = fs.lookup(ctx, ROOT_ID, above)?;
            let entry = fs.lookup(ctx, above.inode, name);
            fs.forget(ctx, above.inode, 1);
            entry
        };
        let flags = job.flags(&place.path);
        let bit = |on, bit| if on { bit } else { 0 };
        let bits = VOLUME | bit(flags.nosuid, NOSUID) | bit(flags.nodev, NODEV) | bit(flags.noexec, NOEXEC);
        entry.map(|e| tagged(e, bits))
    }

    fn ceph_root(&self, path: &Path, socket: (u64, u64)) -> Result<Entry> {
        let ceph = self.attach(path, socket)?;
        let mut root = match ceph.client.call(&Request::Getattr { node: proto::ROOT_NODE })? {
            Reply::Attr(a) => ceph.make_entry(proto::ROOT_NODE, a)?,
            _ => return unexpected(),
        };
        if self.submounts.load(Ordering::Relaxed) {
            root.attr.flags |= fuse::ATTR_SUBMOUNT;
        }
        Ok(root)
    }

    fn forget_inner(&self, ctx: Context, inode: u64, count: u64) {
        if inode & VOLUME != 0 {
            if let Ok((fs, id)) = self.side(inode) {
                fs.forget(ctx, id, count);
            }
            return;
        }
        let shallow = self.shallow.read().unwrap();
        if !shallow.contains_key(&inode) {
            return self.inner.forget(ctx, inode, count);
        }
        drop(shallow);
        let mut shallow = self.shallow.write().unwrap();
        if let Some(s) = shallow.get_mut(&inode) {
            s.refs = s.refs.saturating_sub(count);
            if s.refs == 0 {
                shallow.remove(&inode);
            }
        }
        self.inner.forget(ctx, inode, count);
    }
}

impl<F: FileSystem<Inode = u64, Handle = u64> + Send + Sync> SerializableFileSystem for Mux<F> {}

impl<F: FileSystem<Inode = u64, Handle = u64>> FileSystem for Mux<F> {
    type Inode = u64;
    type Handle = u64;
    type DirIter = Entries<F::DirIter>;

    fn init(&self, capable: FsOptions) -> Result<FsOptions> {
        self.reset();
        let submounts = self.announce && capable.contains(FsOptions::SUBMOUNTS);
        self.submounts.store(submounts, Ordering::Relaxed);
        let mut shallow = self.shallow.write().unwrap();
        shallow.clear();
        if let Some((fs, _)) = &self.volumes {
            fs.init(capable)?;
        }
        self.inner.init(capable)
    }

    fn destroy(&self) {
        self.reset();
        let mut shallow = self.shallow.write().unwrap();
        shallow.clear();
        if let Some((fs, _)) = &self.volumes {
            fs.destroy();
        }
        self.inner.destroy()
    }

    fn lookup(&self, ctx: Context, parent: u64, name: LookupName<'_>) -> Result<Entry> {
        if !is_ceph(parent) {
            return self.lookup_inner(ctx, parent, name);
        }
        self.ceph(parent)?.entry(Request::Lookup { parent: parent & LOCAL, name: bytes(&name) })
    }

    fn forget(&self, ctx: Context, inode: u64, count: u64) {
        self.batch_forget(ctx, vec![(inode, count)])
    }

    fn batch_forget(&self, ctx: Context, requests: Vec<(u64, u64)>) {
        let mut ceph: HashMap<usize, Vec<(u64, u64)>> = HashMap::new();
        for (inode, count) in requests {
            if is_ceph(inode) {
                ceph.entry(index(inode)).or_default().push((inode & LOCAL, count));
                continue;
            }
            self.forget_inner(ctx, inode, count);
        }
        for (i, nodes) in ceph {
            if let Ok(m) = self.ceph(CEPH | (i as u64) << INDEX_SHIFT) {
                for chunk in nodes.chunks(4096) {
                    let _ = m.ok(Request::Forget { nodes: chunk.to_vec() });
                }
            }
        }
    }

    fn getattr(&self, mut ctx: Context, inode: u64, handle: Option<u64>) -> Result<(fuse::Attr, Duration)> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.getattr(ctx, id, handle).map(|(a, t)| (shown(a, inode), t));
        }
        self.ceph(inode)?.get_attr(Request::Getattr { node: inode & LOCAL })
    }

    fn setattr(
        &self,
        mut ctx: Context,
        inode: u64,
        mut attr: fuse::SetattrIn,
        handle: Option<u64>,
        valid: SetattrValid,
    ) -> Result<(fuse::Attr, Duration)> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            if valid.contains(SetattrValid::MODE) && flags(inode).noexec {
                let now = fs.getattr(ctx, id, None)?.0.mode;
                attr.mode = flags(inode).wanted(now, attr.mode);
            }
            return fs.setattr(ctx, id, attr, handle, valid).map(|(a, t)| (shown(a, inode), t));
        }
        let mut mask = 0;
        for (theirs, ours) in [
            (SetattrValid::MODE, proto::SET_MODE),
            (SetattrValid::UID, proto::SET_UID),
            (SetattrValid::GID, proto::SET_GID),
            (SetattrValid::SIZE, proto::SET_SIZE),
            (SetattrValid::ATIME, proto::SET_ATIME),
            (SetattrValid::MTIME, proto::SET_MTIME),
            (SetattrValid::ATIME_NOW, proto::SET_ATIME_NOW),
            (SetattrValid::MTIME_NOW, proto::SET_MTIME_NOW),
            (SetattrValid::CTIME, proto::SET_CTIME),
        ] {
            if valid.contains(theirs) {
                mask |= ours;
            }
        }
        let time = |sec: u64, nsec| proto::Time { sec: sec as i64, nsec };
        let uid = if mask & proto::SET_UID == 0 { 0 } else { self.ids.uid_to_host(attr.uid)? };
        let mut gid = if mask & proto::SET_GID == 0 { 0 } else { self.ids.gid_to_host(attr.gid)? };
        let ceph = self.ceph_mut(inode)?;
        let job = &ceph.client.hello;
        if mask & proto::SET_GID != 0 && gid == job.gid {
            // It may already look that way. Copying a file's owner, as programs
            // do, must not take it away from the group it really has.
            let now = match ceph.client.call(&Request::Getattr { node: inode & LOCAL })? {
                Reply::Attr(a) => a.gid,
                _ => return unexpected(),
            };
            if self.ids.group(now, job) == gid {
                gid = now;
            }
        }
        let set = proto::SetAttr {
            valid: mask,
            mode: attr.mode,
            uid,
            gid,
            size: attr.size,
            atime: time(attr.atime, attr.atimensec),
            mtime: time(attr.mtime, attr.mtimensec),
            ctime: time(attr.ctime, attr.ctimensec),
        };
        ceph.get_attr(Request::Setattr {
            node: inode & LOCAL,
            set,
            fh: handle.map(file),
        })
    }

    fn readlink(&self, mut ctx: Context, inode: u64) -> Result<Vec<u8>> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.readlink(ctx, id);
        }
        match self.ceph(inode)?.client.call(&Request::Readlink { node: inode & LOCAL })? {
            Reply::Bytes(b) => Ok(b),
            _ => unexpected(),
        }
    }

    fn symlink(&self, mut ctx: Context, target: &CStr, parent: u64, name: FileName<'_>, mut ext: Extensions) -> Result<Entry> {
        if !is_ceph(parent) {
            let (fs, id, _as) = self.make(&mut ctx, &mut ext, parent)?;
            return fs.symlink(ctx, target, id, name, ext).map(|e| tagged(e, parent & VOLUME_BITS));
        }
        let (name, target) = (bytes(&name), bytes(target));
        self.ceph_mut(parent)?.entry(Request::Symlink { parent: parent & LOCAL, name, target })
    }

    fn mknod(
        &self,
        mut ctx: Context,
        parent: u64,
        name: FileName<'_>,
        mode: u32,
        rdev: u32,
        umask: u32,
        mut ext: Extensions,
    ) -> Result<Entry> {
        if !is_ceph(parent) {
            let (fs, id, _as) = self.make(&mut ctx, &mut ext, parent)?;
            return fs.mknod(ctx, id, name, mode, rdev, umask, ext).map(|e| tagged(e, parent & VOLUME_BITS));
        }
        if mode & libc::S_IFMT == libc::S_IFCHR && rdev != 0 {
            return err(libc::EPERM);
        }
        let (name, mode) = (bytes(&name), mode & !umask);
        self.ceph_mut(parent)?.entry(Request::Mknod { parent: parent & LOCAL, name, mode })
    }

    fn mkdir(
        &self,
        mut ctx: Context,
        parent: u64,
        name: FileName<'_>,
        mode: u32,
        umask: u32,
        mut ext: Extensions,
    ) -> Result<Entry> {
        if !is_ceph(parent) {
            let place = self.place(parent);
            let (fs, id, _as) = self.make(&mut ctx, &mut ext, parent)?;
            let make = || fs.mkdir(ctx, id, name, mode, umask, ext).map(|e| tagged(e, parent & VOLUME_BITS));
            return match place {
                Some(place) => self.track(parent, place.child(name.to_bytes()), make),
                None => make(),
            };
        }
        let (name, mode) = (bytes(&name), mode & !umask);
        self.ceph_mut(parent)?.entry(Request::Mkdir { parent: parent & LOCAL, name, mode })
    }

    fn unlink(&self, mut ctx: Context, parent: u64, name: FileName<'_>) -> Result<()> {
        if !is_ceph(parent) {
            let (fs, id, _as) = self.act(&mut ctx, parent)?;
            return fs.unlink(ctx, id, name);
        }
        self.ceph_mut(parent)?.ok(Request::Unlink { parent: parent & LOCAL, name: bytes(&name) })
    }

    fn rmdir(&self, mut ctx: Context, parent: u64, name: FileName<'_>) -> Result<()> {
        if !is_ceph(parent) {
            let (fs, id, _as) = self.act(&mut ctx, parent)?;
            return fs.rmdir(ctx, id, name);
        }
        self.ceph_mut(parent)?.ok(Request::Rmdir { parent: parent & LOCAL, name: bytes(&name) })
    }

    fn rename(
        &self,
        mut ctx: Context,
        olddir: u64,
        oldname: FileName<'_>,
        newdir: u64,
        newname: FileName<'_>,
        flags: u32,
    ) -> Result<()> {
        if !is_ceph(olddir) && !is_ceph(newdir) {
            // Moving one of these would leave its path in `shallow` wrong.
            if olddir == ROOT_ID || newdir == ROOT_ID {
                return err(libc::EXDEV);
            }
            if olddir & VOLUME_BITS != newdir & VOLUME_BITS {
                return err(libc::EXDEV);
            }
            let (_, newdir) = self.side(newdir)?;
            let (fs, olddir, _as) = self.act(&mut ctx, olddir)?;
            return fs.rename(ctx, olddir, oldname, newdir, newname, flags);
        }
        let ceph = self.same(olddir, newdir)?;
        if flags != 0 {
            return err(libc::EINVAL);
        }
        ceph.ok(Request::Rename {
            parent: olddir & LOCAL,
            name: bytes(&oldname),
            newparent: newdir & LOCAL,
            newname: bytes(&newname),
        })
    }

    fn link(&self, mut ctx: Context, inode: u64, newparent: u64, newname: FileName<'_>) -> Result<Entry> {
        if !is_ceph(inode) && !is_ceph(newparent) {
            if inode & VOLUME_BITS != newparent & VOLUME_BITS {
                return err(libc::EXDEV);
            }
            let (_, id) = self.side(inode)?;
            let (fs, parent, _as) = self.act(&mut ctx, newparent)?;
            return fs.link(ctx, id, parent, newname).map(|e| tagged(e, newparent & VOLUME_BITS));
        }
        self.same(inode, newparent)?.entry(Request::Link {
            node: inode & LOCAL,
            newparent: newparent & LOCAL,
            newname: bytes(&newname),
        })
    }

    fn open(&self, mut ctx: Context, inode: u64, kill_priv: bool, flags: u32) -> Result<(Option<u64>, OpenOptions)> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.open(ctx, id, kill_priv, flags);
        }
        let write = flags as i32 & (libc::O_ACCMODE | libc::O_TRUNC) != libc::O_RDONLY;
        let ceph = if write { self.ceph_mut(inode)? } else { self.ceph(inode)? };
        match ceph.client.call(&Request::Open { node: inode & LOCAL, flags })? {
            Reply::Handle(fh) => ceph.opened(fh, flags),
            _ => unexpected(),
        }
    }

    fn create(
        &self,
        mut ctx: Context,
        parent: u64,
        name: FileName<'_>,
        mode: u32,
        kill_priv: bool,
        flags: u32,
        umask: u32,
        mut ext: Extensions,
    ) -> Result<(Entry, Option<u64>, OpenOptions)> {
        if !is_ceph(parent) {
            let (fs, id, _as) = self.make(&mut ctx, &mut ext, parent)?;
            let made = fs.create(ctx, id, name, mode, kill_priv, flags, umask, ext);
            return made.map(|(e, fh, options)| (tagged(e, parent & VOLUME_BITS), fh, options));
        }
        let ceph = self.ceph_mut(parent)?;
        let (name, mode) = (bytes(&name), mode & !umask);
        match ceph.client.call(&Request::Create { parent: parent & LOCAL, name, mode, flags })? {
            Reply::Created { node, attr, fh } => {
                let (fh, options) = ceph.opened(fh, flags)?;
                Ok((ceph.make_entry(node, attr)?, fh, options))
            }
            _ => unexpected(),
        }
    }

    fn read<W: ZeroCopyWriter>(
        &self,
        ctx: Context,
        inode: u64,
        handle: u64,
        mut w: W,
        size: u32,
        off: u64,
        lock_owner: Option<u64>,
        flags: u32,
    ) -> Result<usize> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.read(ctx, id, handle, w, size, off, lock_owner, flags);
        }
        let ceph = self.ceph(inode)?;
        let len = size.min(proto::LANE_BUF as u32);
        let mut lane = ceph.client.hold();
        let n = match lane.call(&Request::Read { fh: file(handle), off, len })? {
            Reply::Count(n) if n <= len as u64 => n as usize,
            _ => return unexpected(),
        };
        if n == 0 {
            return Ok(0);
        }
        w.read_from_file_at(lane.shared(), n, read_offset(n), None)
    }

    fn write<R: ZeroCopyReader>(
        &self,
        ctx: Context,
        inode: u64,
        handle: u64,
        mut r: R,
        size: u32,
        off: u64,
        lock_owner: Option<u64>,
        delayed_write: bool,
        kill_priv: bool,
        flags: u32,
    ) -> Result<usize> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs
                .write(ctx, id, handle, r, size, off, lock_owner, delayed_write, kill_priv, flags);
        }
        let ceph = self.ceph_mut(inode)?;
        let mut lane = ceph.client.hold();
        let want = size.min(proto::LANE_BUF as u32) as usize;
        let len = r.write_to_file_at(lane.shared(), want, 0, None)? as u32;
        // `flags` has the file's present flags, which fcntl can change. Data from
        // a mapping already has its place.
        let append = handle & APPEND != 0 && flags as i32 & libc::O_APPEND != 0 && !delayed_write;
        match lane.call(&Request::Write { fh: file(handle), off, len, append, delayed: delayed_write })? {
            Reply::Count(n) if n <= len as u64 => Ok(n as usize),
            _ => unexpected(),
        }
    }

    fn flush(&self, ctx: Context, inode: u64, handle: u64, lock_owner: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.flush(ctx, id, handle, lock_owner);
        }
        // Ceph's capabilities keep other clients coherent without writing the
        // data out, but close() is where many programs look for errors.
        self.ceph(inode)?.ok(Request::Flush { fh: file(handle) })
    }

    fn fsync(&self, ctx: Context, inode: u64, datasync: bool, handle: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.fsync(ctx, id, datasync, handle);
        }
        self.ceph(inode)?.ok(Request::Fsync { fh: file(handle), datasync })
    }

    fn fallocate(&self, ctx: Context, inode: u64, handle: u64, mode: u32, off: u64, len: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.fallocate(ctx, id, handle, mode, off, len);
        }
        self.ceph_mut(inode)?.ok(Request::Fallocate { fh: file(handle), mode, off, len })
    }

    fn release(
        &self,
        ctx: Context,
        inode: u64,
        flags: u32,
        handle: u64,
        flush: bool,
        flock_release: bool,
        lock_owner: Option<u64>,
    ) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.release(ctx, id, flags, handle, flush, flock_release, lock_owner);
        }
        self.ceph(inode)?.ok(Request::Release { fh: file(handle) })
    }

    fn statfs(&self, mut ctx: Context, inode: u64) -> Result<libc::statvfs64> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.statfs(ctx, id);
        }
        match self.ceph(inode)?.client.call(&Request::Statfs { node: inode & LOCAL })? {
            Reply::Statfs(s) => {
                // Safe: all-zero is a valid statvfs64.
                let mut st: libc::statvfs64 = unsafe { std::mem::zeroed() };
                st.f_bsize = s.bsize as _;
                st.f_frsize = s.frsize as _;
                st.f_blocks = s.blocks as _;
                st.f_bfree = s.bfree as _;
                st.f_bavail = s.bavail as _;
                st.f_files = s.files as _;
                st.f_ffree = s.ffree as _;
                st.f_namemax = s.namemax as _;
                Ok(st)
            }
            _ => unexpected(),
        }
    }

    fn setxattr(
        &self,
        mut ctx: Context,
        inode: u64,
        name: &CStr,
        value: &[u8],
        flags: u32,
        extra: SetxattrFlags,
    ) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.setxattr(ctx, id, name, value, flags, extra);
        }
        self.xattr_enabled()?;
        let (name, value) = (bytes(name), value.to_vec());
        self.ceph_mut(inode)?.ok(Request::Setxattr { node: inode & LOCAL, name, value, flags })
    }

    fn getxattr(&self, mut ctx: Context, inode: u64, name: &CStr, size: u32) -> Result<GetxattrReply> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            if flags(inode).nosuid && name == c"security.capability" {
                return err(libc::ENODATA);
            }
            return fs.getxattr(ctx, id, name, size);
        }
        self.xattr_enabled()?;
        // Asked for before every write; the broker would refuse it anyway.
        if name.to_bytes().starts_with(b"security.") {
            return err(libc::ENODATA);
        }
        let req = Request::Getxattr { node: inode & LOCAL, name: bytes(name), size };
        match self.ceph(inode)?.client.call(&req)? {
            Reply::Count(n) => Ok(GetxattrReply::Count(n as u32)),
            Reply::Bytes(b) => Ok(GetxattrReply::Value(b)),
            _ => unexpected(),
        }
    }

    fn listxattr(&self, mut ctx: Context, inode: u64, size: u32) -> Result<ListxattrReply> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.listxattr(ctx, id, size);
        }
        self.xattr_enabled()?;
        match self.ceph(inode)?.client.call(&Request::Listxattr { node: inode & LOCAL, size })? {
            Reply::Count(n) => Ok(ListxattrReply::Count(n as u32)),
            Reply::Bytes(b) => Ok(ListxattrReply::Names(b)),
            _ => unexpected(),
        }
    }

    fn removexattr(&self, mut ctx: Context, inode: u64, name: &CStr) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.removexattr(ctx, id, name);
        }
        self.xattr_enabled()?;
        self.ceph_mut(inode)?.ok(Request::Removexattr { node: inode & LOCAL, name: bytes(name) })
    }

    fn opendir(&self, mut ctx: Context, inode: u64, flags: u32) -> Result<(Option<u64>, OpenOptions)> {
        if !is_ceph(inode) {
            let (fs, id, _as) = self.act(&mut ctx, inode)?;
            return fs.opendir(ctx, id, flags);
        }
        let fh = self.ceph(inode)?.handle(Request::Opendir { node: inode & LOCAL })?;
        Ok((Some(fh), OpenOptions::empty()))
    }

    fn readdir(&self, ctx: Context, inode: u64, handle: u64, size: u32, off: u64) -> Result<Self::DirIter> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.readdir(ctx, id, handle, size, off).map(Entries::Inner);
        }
        match self.ceph(inode)?.client.call(&Request::Readdir { fh: handle & LOCAL, off, max: size })? {
            Reply::Dirents(list) => {
                let named: Vec<_> = list
                    .into_iter()
                    .filter_map(|d| Some((CString::new(d.name.as_slice()).ok()?, d)))
                    .collect();
                Ok(Entries::Ceph(named.into_iter(), None))
            }
            _ => unexpected(),
        }
    }

    fn fsyncdir(&self, ctx: Context, inode: u64, datasync: bool, handle: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.fsyncdir(ctx, id, datasync, handle);
        }
        self.ceph(inode)?.ok(Request::Syncfs)
    }

    fn releasedir(&self, ctx: Context, inode: u64, flags: u32, handle: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.releasedir(ctx, id, flags, handle);
        }
        self.ceph(inode)?.ok(Request::Release { fh: handle & LOCAL })
    }

    fn access(&self, mut ctx: Context, inode: u64, mask: u32) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id, switched) = self.act(&mut ctx, inode)?;
            if switched.is_some() {
                // The guest kernel checks modes itself.
                return fs.getattr(ctx, id, None).map(drop);
            }
            return fs.access(ctx, id, mask);
        }
        // The guest kernel checks modes itself; the broker enforces them.
        Ok(())
    }

    fn lseek(&self, ctx: Context, inode: u64, handle: u64, off: u64, whence: u32) -> Result<u64> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.lseek(ctx, id, handle, off, whence);
        }
        match self.ceph(inode)?.client.call(&Request::Lseek { fh: file(handle), off, whence })? {
            Reply::Count(n) => Ok(n),
            _ => unexpected(),
        }
    }

    fn copyfilerange(
        &self,
        ctx: Context,
        inode_in: u64,
        handle_in: u64,
        offset_in: u64,
        inode_out: u64,
        handle_out: u64,
        offset_out: u64,
        len: u64,
        flags: u64,
    ) -> Result<usize> {
        match (is_ceph(inode_in), is_ceph(inode_out)) {
            (false, false) if inode_in & VOLUME == inode_out & VOLUME => {
                let ((fs, from), (_, to)) = (self.side(inode_in)?, self.side(inode_out)?);
                fs.copyfilerange(ctx, from, handle_in, offset_in, to, handle_out, offset_out, len, flags)
            }
            // The guest then copies the data itself. ENOSYS would turn the
            // call off for the passthrough mounts too.
            (true, true) => err(libc::EOPNOTSUPP),
            _ => err(libc::EXDEV),
        }
    }

    fn syncfs(&self, ctx: Context, inode: u64) -> Result<()> {
        if !is_ceph(inode) {
            let (fs, id) = self.side(inode)?;
            return fs.syncfs(ctx, id);
        }
        self.ceph(inode)?.ok(Request::Syncfs)
    }
}
