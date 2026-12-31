//! Request handling. Everything in a `Request` is untrusted.

use cephfs_proto::*;
use std::collections::{HashMap, VecDeque};
use std::ffi::CString;
use std::io::{Error, Result};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::ceph::{Dir, File, Found, Inode, Mount, Vino, NO_SNAPSHOT};
use crate::outcome;

/// An inode that the guest remembers. There can be many, so it is kept small.
struct Node {
    /// `None` if it has to be opened again first.
    inode: Option<Arc<Inode>>,
    vino: Vino,
    refs: u64,
    kind: u32,
    /// Whether it was used since it last came up for closing.
    used: bool,
}

#[derive(Default)]
struct Nodes {
    by_id: HashMap<u64, Node>,
    by_vino: HashMap<Vino, u64>,
    /// How many nodes are open.
    open: usize,
    /// Those that may be closed, the next one first. Can name some that are gone,
    /// and leaves out one that is being looked at.
    queue: VecDeque<u64>,
}

impl Nodes {
    fn opened(&mut self, id: u64, vino: Vino) {
        self.open += 1;
        if vino.1 != NO_SNAPSHOT {
            return;
        }
        self.queue.push_back(id);
        if self.queue.len() > 2 * self.open + 1024 {
            let by_id = &self.by_id;
            self.queue.retain(|id| by_id.get(id).is_some_and(|n| n.inode.is_some()));
        }
    }

    /// Find a node that was not used lately, if more than `max` are open. Say
    /// with `decided` whether to close it.
    fn unused(&mut self, max: usize) -> Option<(u64, Arc<Inode>)> {
        while self.open > max {
            let id = self.queue.pop_front()?;
            let Some(node) = self.by_id.get_mut(&id) else { continue };
            if std::mem::take(&mut node.used) {
                self.queue.push_back(id);
            } else if let Some(inode) = &node.inode {
                return Some((id, inode.clone()));
            }
        }
        None
    }

    /// Close a node from `unused`, unless it was used after all.
    fn decided(&mut self, id: u64, close: bool) {
        let Some(node) = self.by_id.get_mut(&id).filter(|n| n.inode.is_some()) else { return };
        if close && !node.used {
            node.inode = None;
            self.open -= 1;
        } else {
            self.queue.push_back(id);
        }
    }

    /// Give a node its inode, unless it is gone or has one again.
    fn reopened(&mut self, id: u64, inode: Arc<Inode>) {
        if let Some(node) = self.by_id.get_mut(&id).filter(|n| n.inode.is_none()) {
            node.inode = Some(inode);
            let vino = node.vino;
            self.opened(id, vino);
        }
    }
}

#[derive(Clone)]
enum Handle {
    File(Arc<File>),
    /// The flag says that it is the root directory.
    Dir(Arc<Dir>, bool),
}

pub struct Limits {
    pub nodes: usize,
    /// Nodes to keep open. Some cannot be closed, so there can be more, up to
    /// MAX_OPEN times as many.
    pub open: usize,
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
    /// The directories on the way to the root, for the quotas they may have.
    _above: Vec<Inode>,
    nodes: Mutex<Nodes>,
    /// Directories with a quota that the guest has forgotten, but may still have
    /// files open in. Only an administrator can set one, so there are not many.
    quotas: Mutex<HashMap<Vino, Arc<Inode>>>,
    /// Held to change what a name in a directory stands for; see `vacant`.
    names: [RwLock<()>; 64],
    handles: RwLock<Handles>,
    next: AtomicU64,
    view: View,
    uid: u32,
    /// Every group the job is in.
    groups: Vec<u32>,
    limits: Limits,
}

/// How the job gets to see the directory.
pub struct View {
    pub read_only: bool,
    pub flags: MountFlags,
    /// Without this, everything is visible.
    pub show: Option<Show>,
}

/// Which entries of the root directory the job sees: those its user can read
/// as their owner, as a member of their group, or as anyone else. As in Linux,
/// only the first of these that fits the user counts.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Show {
    user: bool,
    group: bool,
    world: bool,
}

impl std::str::FromStr for Show {
    type Err = String;

    fn from_str(text: &str) -> std::result::Result<Show, String> {
        let mut show = Show::default();
        for class in text.split('+') {
            match class {
                "user" => show.user = true,
                "group" => show.group = true,
                "world" => show.world = true,
                _ => return Err(format!("{class:?} is not user, group, or world")),
            }
        }
        Ok(show)
    }
}

impl Show {
    /// Directories must let the user in, too.
    fn allows(self, attr: &Attr, uid: u32, groups: &[u32]) -> bool {
        let (wanted, shift) = if attr.uid == uid {
            (self.user, 6)
        } else if groups.contains(&attr.gid) {
            (self.group, 3)
        } else {
            (self.world, 0)
        };
        let need = if attr.mode & libc::S_IFMT == libc::S_IFDIR { 5 } else { 4 };
        wanted && attr.mode >> shift & need == need
    }
}

const MAX_OPEN: usize = 4;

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
///
/// Returns also the directories on the way there.
pub fn descend(top: Inode, path: &str) -> std::result::Result<(Inode, Vec<Inode>), String> {
    path.split('/').try_fold((top, Vec::new()), |(dir, mut above), name| {
        let explain = |why: String| format!("cannot open {path:?} in the share: {name:?}: {why}");
        let found = component(name.into()).and_then(|n| dir.lookup(&n)).map_err(|e| explain(e.to_string()))?;
        match found.inode.kind() {
            libc::S_IFDIR => {
                above.push(dir);
                Ok((found.inode, above))
            }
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
        (root, above): (Inode, Vec<Inode>),
        view: View,
        uid: u32,
        groups: Vec<u32>,
        limits: Limits,
    ) -> Result<Self> {
        if view.show.is_some() && root.in_snapshot() {
            return err(libc::EINVAL);
        }
        let broker = Broker {
            mount,
            root: Arc::new(root),
            _above: above,
            nodes: Mutex::default(),
            quotas: Mutex::default(),
            names: std::array::from_fn(|_| RwLock::default()),
            handles: RwLock::default(),
            next: AtomicU64::new(ROOT_NODE + 1),
            view,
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
        // Not in the queue, so it stays open.
        let kind = inode.kind();
        fresh.by_id.insert(ROOT_NODE, Node { inode: Some(inode), vino, refs: 1, kind, used: false });
        let old = std::mem::replace(&mut *self.nodes.lock().unwrap(), fresh);
        drop(old);
        let old = std::mem::take(&mut *self.quotas.lock().unwrap());
        drop(old);
        Ok(())
    }

    fn node(&self, id: u64) -> Result<Arc<Inode>> {
        let mut nodes = self.nodes.lock().unwrap();
        let Some(node) = nodes.by_id.get_mut(&id) else { return err(libc::ESTALE) };
        node.used = true;
        if let Some(inode) = &node.inode {
            return Ok(inode.clone());
        }
        let (vino, kind) = (node.vino, node.kind);
        drop(nodes);
        let inode = self.mount.reopen(vino, kind).map_err(|e| match e.raw_os_error() {
            // Deleted, or moved to where our key does not reach.
            Some(libc::ENOENT | libc::EACCES | libc::EPERM) => Error::from_raw_os_error(libc::ESTALE),
            _ => e,
        })?;
        let inode = Arc::new(inode);
        self.nodes.lock().unwrap().reopened(id, inode.clone());
        self.close_unused();
        Ok(inode)
    }

    /// Close nodes until few enough are open. This may have to ask Ceph about
    /// each, so it stops early if they turn out to be needed.
    fn close_unused(&self) {
        for _ in 0..4 {
            let Some((id, inode)) = self.nodes.lock().unwrap().unused(self.limits.open) else { return };
            let close = inode.can_reopen();
            self.nodes.lock().unwrap().decided(id, close);
        }
    }

    fn full(&self, nodes: &Nodes, extra: usize) -> bool {
        nodes.by_id.len() >= self.limits.nodes + extra || nodes.open >= self.limits.open * MAX_OPEN + extra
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

    /// A directory whose entries can change. Where some are hidden none can:
    /// the outcome would tell that they exist.
    fn changing(&self, id: u64) -> Result<Arc<Inode>> {
        if id == ROOT_NODE && self.view.show.is_some() {
            return err(libc::EACCES);
        }
        self.parent(id)
    }

    /// Whether the job may know of this entry of the root directory. Snapshots
    /// of that directory would show the others.
    fn visible(&self, found: &Found) -> bool {
        let allows = |show: Show| !found.inode.in_snapshot() && show.allows(&found.attr, self.uid, &self.groups);
        self.view.show.is_none_or(allows)
    }

    /// List a directory; `top` says that it is the root.
    fn list(&self, dir: &Dir, top: bool, mut off: u64, max: u32) -> Result<Vec<Dirent>> {
        loop {
            let mut list = dir.read(off, max)?;
            let Some(last) = list.last().map(|e| e.off) else { return Ok(list) };
            if top && self.view.show.is_some() {
                list.retain(|e| {
                    let find = |name| self.root.lookup(&component(name)?);
                    e.name == b"." || e.name == b".." || find(e.name.clone()).is_ok_and(|f| self.visible(&f))
                });
            }
            // Nothing at all would mean the end of the directory.
            if !list.is_empty() {
                return Ok(list);
            }
            off = last;
        }
    }

    /// A directory about to get a new entry, once there is room to remember it.
    fn growing(&self, id: u64) -> Result<Arc<Inode>> {
        if self.full(&self.nodes.lock().unwrap(), 0) {
            return err(libc::ENFILE);
        }
        self.changing(id)
    }

    fn names(&self, parent: &Inode) -> &RwLock<()> {
        &self.names[parent.address() / 64 % self.names.len()]
    }

    /// For requests that can give a name to a symbolic link.
    fn renaming(&self, parent: &Inode) -> RwLockWriteGuard<'_, ()> {
        self.names(parent).write().unwrap()
    }

    /// For other requests that make something.
    fn naming(&self, parent: &Inode) -> RwLockReadGuard<'_, ()> {
        self.names(parent).read().unwrap()
    }

    /// Fail if the name is taken. libcephfs does not promise to do that for all
    /// that it makes, in particular where the name is a symbolic link's. The
    /// caller keeps the job from changing that in between.
    fn vacant(&self, parent: &Inode, name: CString) -> Result<CString> {
        match parent.lookup(&name) {
            Ok(_) => err(libc::EEXIST),
            Err(e) if e.raw_os_error() == Some(libc::ENOENT) => Ok(name),
            Err(e) => Err(e),
        }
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
            node.used = true;
            // Unless it was closed, this is one reference too many; release it
            // unlocked.
            let extra = Arc::new(found.inode);
            nodes.reopened(id, extra.clone());
            drop(nodes);
            drop(extra);
            self.close_unused();
            return Ok((id, found.attr));
        }
        // Requests that ran at the same time may each have found the last place.
        if self.full(&nodes, MAX_LANES) {
            drop(nodes);
            return err(libc::ENFILE);
        }
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        nodes.by_vino.insert(found.vino, id);
        let (kind, inode) = (found.inode.kind(), Some(Arc::new(found.inode)));
        nodes.by_id.insert(id, Node { inode, vino: found.vino, refs: 1, kind, used: true });
        nodes.opened(id, found.vino);
        drop(nodes);
        self.close_unused();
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
                    nodes.open -= node.inode.is_some() as usize;
                    dead.push(node);
                }
            }
        }
        drop(nodes);
        for node in dead {
            if let Some(inode) = node.inode.filter(|i| i.has_quota()) {
                self.quotas.lock().unwrap().insert(node.vino, inode);
            }
        }
    }

    fn add(&self, handle: Handle) -> Result<u64> {
        let mut handles = self.handles.write().unwrap();
        let dir = matches!(handle, Handle::Dir(..));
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
        self.quotas.lock().unwrap().clear();
        self.mount.clone()
    }

    pub fn check_closed_files(&self) {
        self.mount.check_all_closed(false);
    }

    /// Whether Ceph still accepts us. Once it does not, changes that it had yet
    /// to confirm may be lost.
    pub fn verify(&self) -> Result<()> {
        self.root.getattr().map(drop)
    }

    fn close(&self, id: u64) {
        let mut handles = self.handles.write().unwrap();
        let handle = handles.by_id.remove(&id);
        if matches!(handle, Some(Handle::Dir(..))) {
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

    fn dir(&self, id: u64) -> Result<(Arc<Dir>, bool)> {
        match self.handles.read().unwrap().by_id.get(&id) {
            Some(Handle::Dir(d, top)) => Ok((d.clone(), *top)),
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
        let unseen = matches!(req, Request::Flush { .. } | Request::Write { delayed: true, .. });
        match self.dispatch(req, buf) {
            Ok(mut reply) => {
                if let Reply::Entry { attr, .. } | Reply::Created { attr, .. } | Reply::Attr(attr) = &mut reply {
                    attr.mode = self.view.flags.mode(attr.mode);
                    attr.rdev = self.view.flags.rdev(attr.rdev);
                }
                reply
            }
            Err(e) => {
                outcome::judge(&e, unseen);
                Reply::Err(e.raw_os_error().unwrap_or(libc::EIO))
            }
        }
    }

    fn dispatch(&self, req: Request, buf: &Buf) -> Result<Reply> {
        use Request as R;
        if self.view.read_only && Self::writes(&req) {
            return err(libc::EROFS);
        }
        match req {
            R::Reset => self.reset()?,
            R::Lookup { parent, name } => {
                let found = self.parent(parent)?.lookup(&component(name)?)?;
                if parent == ROOT_NODE && !self.visible(&found) {
                    return err(libc::ENOENT);
                }
                return self.entry(found);
            }
            R::Forget { nodes } => self.forget(nodes),
            R::Getattr { node } => return Ok(Reply::Attr(self.node(node)?.getattr()?.0)),
            R::Setattr { node, mut set, fh } => {
                offset(set.size)?;
                let node = self.node(node)?;
                if set.valid & SET_MODE != 0 && self.view.flags.noexec {
                    set.mode = self.view.flags.wanted(node.getattr()?.0.mode, set.mode);
                }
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
                let parent = self.growing(parent)?;
                let _names = self.renaming(&parent);
                let name = self.vacant(&parent, component(name)?)?;
                return self.entry(parent.symlink(&name, &target)?);
            }
            R::Mknod { parent, name, mode } => {
                // No block devices. Character device 0:0 marks a deleted file in
                // an overlay, and is the only one that gets this far.
                if !matches!(mode & libc::S_IFMT, libc::S_IFREG | libc::S_IFIFO | libc::S_IFSOCK | libc::S_IFCHR) {
                    return err(libc::EPERM);
                }
                let parent = self.growing(parent)?;
                let mode = self.file_mode(&parent, mode)?;
                let _names = self.naming(&parent);
                let name = self.vacant(&parent, component(name)?)?;
                return self.entry(parent.mknod(&name, mode)?);
            }
            R::Mkdir { parent, name, mode } => {
                let parent = self.growing(parent)?;
                let _names = self.naming(&parent);
                let name = self.vacant(&parent, component(name)?)?;
                return self.entry(parent.mkdir(&name, mode & 0o7777)?);
            }
            R::Unlink { parent, name } => self.changing(parent)?.unlink(&component(name)?)?,
            R::Rmdir { parent, name } => self.changing(parent)?.rmdir(&component(name)?)?,
            R::Rename { parent, name, newparent, newname } => {
                let to = self.changing(newparent)?;
                let from = self.changing(parent)?;
                let _names = self.renaming(&to);
                from.rename(&component(name)?, &to, &component(newname)?)?;
            }
            R::Link { node, newparent, newname } => {
                let (parent, name) = (self.changing(newparent)?, component(newname)?);
                let node = self.node(node)?;
                if node.is_dir() {
                    return err(libc::EPERM);
                }
                let _names = self.renaming(&parent);
                let name = self.vacant(&parent, name)?;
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
            R::Write { fh, off, len, append, delayed: _ } => {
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
                return Ok(Reply::Handle(self.add(Handle::Dir(Arc::new(dir), node == ROOT_NODE))?));
            }
            R::Readdir { fh, off, max } => {
                offset(off)?;
                let (dir, top) = self.dir(fh)?;
                return Ok(Reply::Dirents(self.list(&dir, top, off, max.min(MAX_READDIR))?));
            }
            R::Statfs { node } => return Ok(Reply::Statfs(self.node(node)?.statfs()?)),
            R::Getxattr { node, name, size } => {
                if !readable_xattr(&name) {
                    return err(libc::ENODATA);
                }
                let mut value = vec![0; (size as usize).min(MAX_XATTR)];
                let node = self.node(node)?;
                node.check_readable(self.uid)?;
                let n = node.getxattr(&xattr_name(name)?, &mut value)?;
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

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_the_first_class_that_fits_counts() {
        let shows = |show: &str, uid, gid, mode| {
            let attr = Attr { uid, gid, mode, ..Attr::default() };
            show.parse::<Show>().unwrap().allows(&attr, 1, &[10, 11])
        };
        const D: u32 = libc::S_IFDIR;
        for (show, uid, gid, mode, want) in [
            ("user+group", 1, 0, D | 0o700, true),
            ("user+group", 0, 11, D | 0o2770, true),
            ("user+group", 0, 0, D | 0o755, false),
            ("user+group", 0, 12, D | 0o775, false),
            ("world", 0, 0, D | 0o755, true),
            ("world", 0, 12, D | 0o771, false),
            // The world can read these, but the user is not just anyone there.
            ("world", 0, 10, D | 0o755, false),
            ("user", 0, 10, D | 0o770, false),
            ("group", 1, 10, D | 0o770, false),
            ("user+group+world", 1, 10, D | 0o077, false),
            ("user+group+world", 0, 10, D | 0o707, false),
            // Directories need both permissions, files only one.
            ("group", 0, 10, D | 0o740, false),
            ("group", 0, 10, D | 0o710, false),
            ("group", 0, 10, libc::S_IFREG | 0o640, true),
        ] {
            assert_eq!(shows(show, uid, gid, mode), want, "{show} {uid}:{gid} {mode:o}");
        }
        for bad in ["", "all", "user+", "user,group"] {
            assert!(bad.parse::<Show>().is_err(), "{bad:?}");
        }
    }
}
