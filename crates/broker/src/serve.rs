//! Request handling. Everything in a `Request` is untrusted.

use cephfs_proto::*;
use std::collections::HashMap;
use std::ffi::CString;
use std::io::{Error, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock};

use crate::ceph::{Dir, File, Found, Inode, Mount, Vino};

struct Node {
    inode: Arc<Inode>,
    vino: Vino,
    refs: u64,
}

#[derive(Default)]
struct Nodes {
    by_id: HashMap<u64, Node>,
    by_vino: HashMap<Vino, u64>,
}

#[derive(Clone)]
enum Handle {
    File(Arc<File>),
    Dir(Arc<Dir>),
}

pub struct Limits {
    pub nodes: usize,
    pub handles: usize,
    /// Directory handles, which also count as handles, hold a listing each.
    pub dirs: usize,
}

#[derive(Default)]
struct Handles {
    by_id: HashMap<u64, Handle>,
    dirs: usize,
}

pub struct Broker {
    mount: Arc<Mount>,
    root: Arc<Inode>,
    nodes: Mutex<Nodes>,
    handles: RwLock<Handles>,
    next: AtomicU64,
    read_only: bool,
    uid: u32,
    /// Every group the job is in.
    groups: Vec<u32>,
    limits: Limits,
}

/// One lane's shared memory, LANE_BUF bytes.
pub struct Buf(pub *mut u8);
unsafe impl Send for Buf {}

fn err<T>(errno: i32) -> Result<T> {
    Err(Error::from_raw_os_error(errno))
}

/// A single path component. "." and ".." are refused, so no request can name
/// anything above the root.
fn component(name: Vec<u8>) -> Result<CString> {
    if name.is_empty() || name == b"." || name == b".." || name.contains(&b'/') {
        return err(libc::EINVAL);
    }
    if name.len() > 255 {
        return err(libc::ENAMETOOLONG);
    }
    CString::new(name).or_else(|_| err(libc::EINVAL))
}

/// Find the directory `path` names below `top` as the job's user would: each
/// directory on the way must let that user through, and links are refused.
pub fn descend(top: Inode, path: &str) -> std::result::Result<Inode, String> {
    path.split('/').try_fold(top, |dir, name| {
        let explain = |why: String| format!("cannot open {path:?} in the share: {name:?}: {why}");
        let found = component(name.into()).and_then(|n| dir.lookup(&n)).map_err(|e| explain(e.to_string()))?;
        match found.inode.kind() {
            libc::S_IFDIR => Ok(found.inode),
            libc::S_IFLNK => Err(explain("symbolic links are not followed".into())),
            _ => Err(explain(Error::from_raw_os_error(libc::ENOTDIR).to_string())),
        }
    })
}

fn offset(off: u64) -> Result<i64> {
    i64::try_from(off).or_else(|_| err(libc::EINVAL))
}

fn readable_xattr(name: &[u8]) -> bool {
    name.starts_with(b"user.") || name.starts_with(b"ceph.")
}

fn xattr_name(name: Vec<u8>) -> Result<CString> {
    if name.len() > 255 {
        return err(libc::ERANGE);
    }
    CString::new(name).or_else(|_| err(libc::EINVAL))
}

/// O_DIRECT is left out: libcephfs would write around its own cache and then
/// go on serving the old data from it.
const OPEN_FLAGS: i32 = libc::O_ACCMODE
    | libc::O_TRUNC
    | libc::O_APPEND
    | libc::O_SYNC
    | libc::O_DSYNC
    | libc::O_NOFOLLOW;

fn open_flags(flags: u32) -> Result<i32> {
    let flags = flags as i32 & OPEN_FLAGS;
    match flags & libc::O_ACCMODE {
        libc::O_RDONLY | libc::O_WRONLY | libc::O_RDWR => Ok(flags),
        _ => err(libc::EINVAL),
    }
}

impl Broker {
    /// Serve `root`, a directory of `mount`.
    pub fn new(
        mount: Arc<Mount>,
        root: Inode,
        read_only: bool,
        uid: u32,
        groups: Vec<u32>,
        limits: Limits,
    ) -> Result<Self> {
        let broker = Broker {
            mount,
            root: Arc::new(root),
            nodes: Mutex::default(),
            handles: RwLock::default(),
            next: AtomicU64::new(ROOT_NODE + 1),
            read_only,
            uid,
            groups,
            limits,
        };
        broker.reset()?;
        Ok(broker)
    }

    fn reset(&self) -> Result<()> {
        let old = std::mem::take(&mut *self.handles.write().unwrap());
        drop(old);
        let inode = self.root.clone();
        let (_, vino) = inode.getattr()?;
        let mut fresh = Nodes::default();
        fresh.by_vino.insert(vino, ROOT_NODE);
        fresh.by_id.insert(ROOT_NODE, Node { inode, vino, refs: 1 });
        let old = std::mem::replace(&mut *self.nodes.lock().unwrap(), fresh);
        drop(old);
        Ok(())
    }

    fn node(&self, id: u64) -> Result<Arc<Inode>> {
        match self.nodes.lock().unwrap().by_id.get(&id) {
            Some(n) => Ok(n.inode.clone()),
            None => err(libc::ESTALE),
        }
    }

    /// A node that names can be looked up in.
    fn parent(&self, id: u64) -> Result<Arc<Inode>> {
        let node = self.node(id)?;
        if node.is_dir() {
            Ok(node)
        } else {
            err(libc::ENOTDIR)
        }
    }

    /// A directory about to get a new entry, once there is room to remember it.
    fn growing(&self, id: u64) -> Result<Arc<Inode>> {
        if self.nodes.lock().unwrap().by_id.len() >= self.limits.nodes {
            return err(libc::ENFILE);
        }
        self.parent(id)
    }

    /// Mode for a new file. As on a local filesystem, a user cannot make a
    /// setgid program for a group they are not in.
    fn file_mode(&self, parent: &Inode, mode: u32) -> Result<u32> {
        let setgid = libc::S_ISGID | libc::S_IXGRP;
        if mode & setgid == setgid {
            let dir = parent.getattr()?.0;
            if dir.mode & libc::S_ISGID != 0 && !self.groups.contains(&dir.gid) {
                return Ok(mode & !libc::S_ISGID);
            }
        }
        Ok(mode)
    }

    /// Whether a mode can be set. Before a write to another user's setuid or
    /// setgid file, the guest clears those bits; nothing else is allowed there.
    fn check_mode(&self, node: &Inode, mode: u32) -> Result<()> {
        let now = node.getattr()?.0;
        if now.uid == self.uid {
            return Ok(());
        }
        let special = libc::S_ISUID | libc::S_ISGID;
        let changed = (now.mode ^ mode) & 0o7777;
        if node.kind() != libc::S_IFREG || changed & !special != 0 || changed & mode != 0 {
            return err(libc::EPERM);
        }
        node.open(libc::O_WRONLY).map(drop)
    }

    /// Issue or reuse the id for an inode and count one lookup.
    fn remember(&self, found: Found) -> Result<(u64, Attr)> {
        let mut nodes = self.nodes.lock().unwrap();
        if let Some(&id) = nodes.by_vino.get(&found.vino) {
            let node = nodes.by_id.get_mut(&id).unwrap();
            node.refs += 1;
            // `found.inode` is an extra reference; release it unlocked.
            drop(nodes);
            return Ok((id, found.attr));
        }
        // Requests that ran at the same time may each have found the last place.
        if nodes.by_id.len() >= self.limits.nodes + MAX_LANES {
            drop(nodes);
            return err(libc::ENFILE);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        nodes.by_vino.insert(found.vino, id);
        nodes.by_id.insert(id, Node { inode: Arc::new(found.inode), vino: found.vino, refs: 1 });
        Ok((id, found.attr))
    }

    fn entry(&self, found: Found) -> Result<Reply> {
        let (node, attr) = self.remember(found)?;
        Ok(Reply::Entry { node, attr })
    }

    fn forget(&self, list: Vec<(u64, u64)>) {
        let mut dead = Vec::new();
        let mut nodes = self.nodes.lock().unwrap();
        for (id, count) in list {
            if id == ROOT_NODE {
                continue;
            }
            if let Some(node) = nodes.by_id.get_mut(&id) {
                node.refs = node.refs.saturating_sub(count);
                if node.refs == 0 {
                    let node = nodes.by_id.remove(&id).unwrap();
                    nodes.by_vino.remove(&node.vino);
                    dead.push(node);
                }
            }
        }
        drop(nodes);
        drop(dead);
    }

    fn add(&self, handle: Handle) -> Result<u64> {
        let mut handles = self.handles.write().unwrap();
        let dir = matches!(handle, Handle::Dir(_));
        if handles.by_id.len() >= self.limits.handles + MAX_LANES || dir && handles.dirs >= self.limits.dirs {
            drop(handles);
            return err(libc::ENFILE);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        handles.by_id.insert(id, handle);
        handles.dirs += dir as usize;
        Ok(id)
    }

    fn room_for_handle(&self) -> Result<()> {
        if self.handles.read().unwrap().by_id.len() >= self.limits.handles {
            return err(libc::ENFILE);
        }
        Ok(())
    }

    /// Forget everything, which closes every file.
    pub fn close_all(&self) -> Arc<Mount> {
        *self.handles.write().unwrap() = Handles::default();
        *self.nodes.lock().unwrap() = Nodes::default();
        self.mount.clone()
    }

    fn close(&self, id: u64) {
        let mut handles = self.handles.write().unwrap();
        let handle = handles.by_id.remove(&id);
        if matches!(handle, Some(Handle::Dir(_))) {
            handles.dirs -= 1;
        }
        // Closing can take a while; do it unlocked.
        drop(handles);
        drop(handle);
    }

    fn file(&self, id: u64) -> Result<Arc<File>> {
        match self.handles.read().unwrap().by_id.get(&id) {
            Some(Handle::File(f)) => Ok(f.clone()),
            _ => err(libc::EBADF),
        }
    }

    fn dir(&self, id: u64) -> Result<Arc<Dir>> {
        match self.handles.read().unwrap().by_id.get(&id) {
            Some(Handle::Dir(d)) => Ok(d.clone()),
            _ => err(libc::EBADF),
        }
    }

    /// A file opened for writing.
    fn writable(&self, id: u64) -> Result<Arc<File>> {
        let file = self.file(id)?;
        if file.writable() {
            Ok(file)
        } else {
            err(libc::EBADF)
        }
    }

    fn writes(req: &Request) -> bool {
        use Request::*;
        match req {
            Setattr { .. } | Symlink { .. } | Mknod { .. } | Mkdir { .. } | Unlink { .. } | Rmdir { .. }
            | Rename { .. } | Link { .. } | Create { .. } | Write { .. } | Fallocate { .. }
            | Setxattr { .. } | Removexattr { .. } => true,
            Open { flags, .. } => {
                let flags = *flags as i32;
                flags & libc::O_ACCMODE != libc::O_RDONLY || flags & libc::O_TRUNC != 0
            }
            Reset | Lookup { .. } | Forget { .. } | Getattr { .. } | Readlink { .. } | Read { .. }
            | Flush { .. } | Fsync { .. } | Lseek { .. } | Release { .. } | Opendir { .. } | Readdir { .. }
            | Statfs { .. } | Getxattr { .. } | Listxattr { .. } | Syncfs => false,
        }
    }

    pub fn handle(&self, req: Request, buf: &Buf) -> Reply {
        match self.dispatch(req, buf) {
            Ok(reply) => reply,
            Err(e) => Reply::Err(e.raw_os_error().unwrap_or(libc::EIO)),
        }
    }

    fn dispatch(&self, req: Request, buf: &Buf) -> Result<Reply> {
        use Request as R;
        if self.read_only && Self::writes(&req) {
            return err(libc::EROFS);
        }
        match req {
            R::Reset => self.reset()?,
            R::Lookup { parent, name } => {
                return self.entry(self.parent(parent)?.lookup(&component(name)?)?);
            }
            R::Forget { nodes } => self.forget(nodes),
            R::Getattr { node } => return Ok(Reply::Attr(self.node(node)?.getattr()?.0)),
            R::Setattr { node, set, fh } => {
                offset(set.size)?;
                let node = self.node(node)?;
                if set.valid & SET_SIZE != 0 && node.kind() != libc::S_IFREG {
                    return err(if node.is_dir() { libc::EISDIR } else { libc::EINVAL });
                }
                if set.valid & SET_MODE != 0 {
                    self.check_mode(&node, set.mode)?;
                }
                let truncate = set.valid & SET_SIZE != 0
                    && set.valid & !(SET_SIZE | SET_MTIME | SET_MTIME_NOW | SET_CTIME) == 0;
                node.setattr(&set).or_else(|e| match fh {
                    // POSIX asks only that the file was opened for writing.
                    Some(fh) if truncate && e.raw_os_error() == Some(libc::EACCES) => {
                        node.truncate(&*self.file(fh)?, set.size)
                    }
                    _ => Err(e),
                })?;
                return Ok(Reply::Attr(node.getattr()?.0));
            }
            R::Readlink { node } => return Ok(Reply::Bytes(self.node(node)?.readlink()?)),
            R::Symlink { parent, name, target } => {
                if target.is_empty() || target.len() >= libc::PATH_MAX as usize {
                    return err(libc::ENAMETOOLONG);
                }
                let target = CString::new(target).or_else(|_| err(libc::EINVAL))?;
                return self.entry(self.growing(parent)?.symlink(&component(name)?, &target)?);
            }
            R::Mknod { parent, name, mode } => {
                // No block devices. Character device 0:0 marks a deleted file in
                // an overlay, and is the only one that gets this far.
                if !matches!(mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFIFO | libc::S_IFSOCK | libc::S_IFCHR) {
                    return err(libc::EPERM);
                }
                let parent = self.growing(parent)?;
                let mode = self.file_mode(&parent, mode)?;
                return self.entry(parent.mknod(&component(name)?, mode)?);
            }
            R::Mkdir { parent, name, mode } => {
                return self.entry(self.growing(parent)?.mkdir(&component(name)?, mode & 0o7777)?);
            }
            R::Unlink { parent, name } => self.parent(parent)?.unlink(&component(name)?)?,
            R::Rmdir { parent, name } => self.parent(parent)?.rmdir(&component(name)?)?,
            R::Rename { parent, name, newparent, newname } => {
                let to = self.parent(newparent)?;
                self.parent(parent)?.rename(&component(name)?, &to, &component(newname)?)?;
            }
            R::Link { node, newparent, newname } => {
                let (parent, name) = (self.parent(newparent)?, component(newname)?);
                let node = self.node(node)?;
                if node.is_dir() {
                    return err(libc::EPERM);
                }
                node.link(&parent, &name)?;
                return self.entry(parent.lookup(&name)?);
            }
            R::Open { node, flags } => {
                let (node, flags) = (self.node(node)?, open_flags(flags)?);
                match node.kind() {
                    libc::S_IFREG => {}
                    libc::S_IFDIR => return err(libc::EISDIR),
                    libc::S_IFLNK => return err(libc::ELOOP),
                    _ => return err(libc::ENXIO),
                }
                self.room_for_handle()?;
                let file = node.open(flags)?;
                return Ok(Reply::Handle(self.add(Handle::File(Arc::new(file)))?));
            }
            R::Create { parent, name, mode, flags } => {
                let flags = open_flags(flags)? | flags as i32 & libc::O_EXCL | libc::O_CREAT;
                self.room_for_handle()?;
                let parent = self.growing(parent)?;
                if parent.in_snapshot() {
                    return err(libc::EROFS);
                }
                let mode = self.file_mode(&parent, mode & 0o7777)?;
                let (found, file) = parent.create(&component(name)?, mode, flags)?;
                if found.inode.kind() != libc::S_IFREG {
                    return err(if found.inode.is_dir() { libc::EISDIR } else { libc::ENXIO });
                }
                let fh = self.add(Handle::File(Arc::new(file)))?;
                match self.remember(found) {
                    Ok((node, attr)) => return Ok(Reply::Created { node, attr, fh }),
                    Err(e) => {
                        self.close(fh);
                        return Err(e);
                    }
                }
            }
            R::Read { fh, off, len } => {
                let (file, off, len) = (self.file(fh)?, offset(off)?, len as usize);
                if len > LANE_BUF {
                    return err(libc::EINVAL);
                }
                // Safe: all within the lane's buffer, which stays mapped.
                let n = unsafe {
                    let start = buf.0.add(LANE_BUF - len);
                    let n = file.read(off, start, len)? as usize;
                    if n < len {
                        std::ptr::copy(start, buf.0.add(LANE_BUF - n), n);
                    }
                    n
                };
                return Ok(Reply::Count(n as u64));
            }
            R::Write { fh, off, len, append } => {
                let (file, off, len) = (self.writable(fh)?, offset(off)?, len as usize);
                let off = if append { -1 } else { off };
                if len > LANE_BUF {
                    return err(libc::EINVAL);
                }
                // Safe: as above. The router may change the bytes while they
                // are copied, which only garbles what it asked to write.
                return Ok(Reply::Count(unsafe { file.write(off, buf.0, len)? }));
            }
            R::Flush { fh } => self.file(fh)?.take_error()?,
            R::Fsync { fh, datasync } => self.file(fh)?.fsync(datasync)?,
            R::Fallocate { fh, mode, off, len } => {
                self.writable(fh)?.fallocate(mode as i32, offset(off)?, offset(len)?)?;
            }
            R::Lseek { fh, off, whence } => {
                if !matches!(whence as i32, libc::SEEK_DATA | libc::SEEK_HOLE) {
                    return err(libc::EINVAL);
                }
                return Ok(Reply::Count(self.file(fh)?.lseek(offset(off)?, whence as i32)?));
            }
            R::Release { fh } => self.close(fh),
            R::Opendir { node } => {
                let dir = self.parent(node)?.opendir()?;
                return Ok(Reply::Handle(self.add(Handle::Dir(Arc::new(dir)))?));
            }
            R::Readdir { fh, off, max } => {
                offset(off)?;
                return Ok(Reply::Dirents(self.dir(fh)?.read(off, max.min(MAX_READDIR))?));
            }
            R::Statfs { node } => return Ok(Reply::Statfs(self.node(node)?.statfs()?)),
            R::Getxattr { node, name, size } => {
                if !readable_xattr(&name) {
                    return err(libc::ENODATA);
                }
                let mut value = vec![0; (size as usize).min(MAX_XATTR)];
                let n = self.node(node)?.getxattr(&xattr_name(name)?, &mut value)?;
                if size == 0 {
                    return Ok(Reply::Count(n as u64));
                }
                value.truncate(n);
                return Ok(Reply::Bytes(value));
            }
            R::Listxattr { node, size } => {
                let mut list = Vec::new();
                for name in self.node(node)?.listxattr()?.split_inclusive(|b| *b == 0) {
                    if name.starts_with(b"user.") {
                        list.extend_from_slice(name);
                    }
                }
                if size == 0 {
                    return Ok(Reply::Count(list.len() as u64));
                }
                if list.len() > size as usize {
                    return err(libc::ERANGE);
                }
                return Ok(Reply::Bytes(list));
            }
            R::Setxattr { node, name, value, flags } => {
                if !name.starts_with(b"user.") {
                    return err(libc::EOPNOTSUPP);
                }
                if value.len() > MAX_XATTR {
                    return err(libc::E2BIG);
                }
                self.node(node)?.setxattr(&xattr_name(name)?, &value, flags as i32)?;
            }
            R::Removexattr { node, name } => {
                if !name.starts_with(b"user.") {
                    return err(libc::EOPNOTSUPP);
                }
                self.node(node)?.removexattr(&xattr_name(name)?)?;
            }
            R::Syncfs => self.mount.sync()?,
        }
        Ok(Reply::Ok)
    }
}
