//! Safe wrappers over the libcephfs low-level API. All `unsafe` use of
//! libcephfs is in this file.
//!
//! A `Mount` carries the one identity every operation runs as.

// The C types differ between platforms.
#![allow(clippy::unnecessary_cast)]

#[allow(non_camel_case_types, non_upper_case_globals, non_snake_case, dead_code)]
#[allow(clippy::all)]
mod ffi {
    include!(concat!(env!("OUT_DIR"), "/ceph.rs"));
}

use cephfs_proto::*;
use std::collections::VecDeque;
use std::ffi::{CStr, CString};
use std::io::{Error, Result};
use std::mem::MaybeUninit;
use std::ptr;
use std::sync::atomic::{AtomicI32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::outcome;

const NOFOLLOW: u32 = libc::AT_SYMLINK_NOFOLLOW as u32;
const WANT: u32 = ffi::CEPH_STATX_BASIC_STATS;
/// CEPH_NOSNAP, the snapshot id of everything outside snapshots.
pub const NO_SNAPSHOT: u64 = -2i64 as u64;

fn check(ret: i64) -> Result<i64> {
    if ret < 0 {
        // Never let ENOSYS through: the guest kernel would then disable the
        // operation for every filesystem on the same virtiofs device.
        let errno = match i32::try_from(-ret) {
            Ok(libc::ENOSYS) => libc::EOPNOTSUPP,
            Ok(e) => e,
            Err(_) => libc::EIO,
        };
        Err(Error::from_raw_os_error(errno))
    } else {
        Ok(ret)
    }
}

fn c(s: &str) -> Result<CString> {
    Ok(CString::new(s)?)
}

/// A configured but unmounted client.
pub struct Setup(*mut ffi::ceph_mount_info);

impl Setup {
    pub fn new(client_id: &str, conf: Option<&str>) -> Result<Self> {
        let mut cm = ptr::null_mut();
        let id = c(client_id)?;
        check(unsafe { ffi::ceph_create(&mut cm, id.as_ptr()) } as i64)?;
        let setup = Setup(cm);
        if let Some(conf) = conf {
            let conf = c(conf)?;
            check(unsafe { ffi::ceph_conf_read_file(cm, conf.as_ptr()) } as i64)?;
        }
        Ok(setup)
    }

    pub fn set(&self, key: &str, value: &str) -> Result<()> {
        let (k, v) = (c(key)?, c(value)?);
        check(unsafe { ffi::ceph_conf_set(self.0, k.as_ptr(), v.as_ptr()) } as i64)?;
        Ok(())
    }

    pub fn mount(self, fs: Option<&str>, root: &str, uid: u32, gid: u32, groups: &[u32]) -> Result<Arc<Mount>> {
        check(unsafe { ffi::ceph_init(self.0) } as i64)?;
        if let Some(fs) = fs {
            let fs = c(fs)?;
            check(unsafe { ffi::ceph_select_filesystem(self.0, fs.as_ptr()) } as i64)?;
        }
        // libcephfs keeps this pointer, so the list must outlive `perm`.
        let mut groups: Box<[u32]> = groups.into();
        let perm = unsafe { ffi::ceph_userperm_new(uid, gid, groups.len() as i32, groups.as_mut_ptr()) };
        if perm.is_null() {
            return Err(Error::from_raw_os_error(libc::ENOMEM));
        }
        let root = c(root)?;
        // The guest applies the umask.
        unsafe { ffi::ceph_umask(self.0, 0) };
        if let Err(e) = check(unsafe { ffi::ceph_mount(self.0, root.as_ptr()) } as i64) {
            unsafe { ffi::ceph_userperm_destroy(perm) };
            return Err(e);
        }
        let cm = self.0;
        std::mem::forget(self);
        let root = unsafe { ffi::ceph_userperm_new(0, 0, 0, ptr::null_mut()) };
        let mount = Arc::new(Mount { cm, perm, root, closed: Mutex::default(), _groups: groups });
        if root.is_null() {
            return Err(Error::from_raw_os_error(libc::ENOMEM));
        }
        Ok(mount)
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        unsafe { ffi::ceph_release(self.0) };
    }
}

pub struct Mount {
    cm: *mut ffi::ceph_mount_info,
    perm: *mut ffi::UserPerm,
    /// Only for what an open file already entitles the job to.
    root: *mut ffi::UserPerm,
    closed: Mutex<VecDeque<Closed>>,
    /// Points into this; never changed.
    _groups: Box<[u32]>,
}
// libcephfs mounts may be used from any number of threads.
unsafe impl Send for Mount {}
unsafe impl Sync for Mount {}

impl Drop for Mount {
    fn drop(&mut self) {
        // Every Inode, File and Dir holds an Arc<Mount>, so none is left.
        let ret = unsafe { ffi::ceph_unmount(self.cm) };
        if ret != 0 {
            eprintln!("cephfs-broker: unmount failed: {}", Error::from_raw_os_error(-ret));
        }
        unsafe {
            ffi::ceph_release(self.cm);
            ffi::ceph_userperm_destroy(self.perm);
            if !self.root.is_null() {
                ffi::ceph_userperm_destroy(self.root);
            }
        }
    }
}

/// One reference on a libcephfs inode.
pub struct Inode {
    m: Arc<Mount>,
    p: *mut ffi::Inode,
    /// File type bits of the mode.
    kind: u32,
    snapshot: bool,
}
unsafe impl Send for Inode {}
unsafe impl Sync for Inode {}

impl Drop for Inode {
    fn drop(&mut self) {
        unsafe { ffi::ceph_ll_put(self.m.cm, self.p) };
    }
}

pub struct File {
    m: Arc<Mount>,
    p: *mut ffi::Fh,
    /// Kept alive by `p`.
    inode: *mut ffi::Inode,
    writable: bool,
    /// When a write fails after it was accepted, libcephfs notes the error on
    /// every handle of the file, and gives it out only when one is closed. This
    /// second handle, good for nothing else, is there to be closed. Can be null.
    watch: Mutex<*mut ffi::Fh>,
    /// Last such error given to the job.
    reported: AtomicI32,
}
unsafe impl Send for File {}
unsafe impl Sync for File {}

impl Drop for File {
    fn drop(&mut self) {
        let watch = *self.watch.get_mut().unwrap();
        // What was written may still be on its way, and once no handle is left
        // libcephfs tells nobody that it failed.
        if !watch.is_null() {
            self.m.settle(Closed { watch, inode: self.inode, since: Instant::now() });
        }
        let ret = unsafe { ffi::ceph_ll_close(self.m.cm, self.p) };
        if ret < 0 && self.writable && watch.is_null() && ret != -self.reported.load(Ordering::Relaxed) {
            lost(ret);
        }
    }
}

fn lost(ret: i32) {
    outcome::failed(&format!("data was lost after a file was closed: {}", Error::from_raw_os_error(-ret)));
}

/// A written file that the job has closed.
struct Closed {
    /// Collects the errors, and keeps `inode` alive.
    watch: *mut ffi::Fh,
    inode: *mut ffi::Inode,
    since: Instant,
}
unsafe impl Send for Closed {}

/// How long to wait before asking whether a closed file is written, and how
/// many may wait. By then the answer is normally known. A deleted file keeps
/// its space until it has been dealt with.
const SETTLE_TIME: Duration = Duration::from_secs(5);
const MAX_CLOSED: usize = 1024;

struct Cursor {
    p: *mut ffi::ceph_dir_result,
    /// Offset the next entry will be read from; `None` forces a seek.
    pos: Option<u64>,
    /// Entry at that offset which did not fit in the last reply.
    held: Option<Dirent>,
}
unsafe impl Send for Cursor {}

pub struct Dir {
    m: Arc<Mount>,
    cur: Mutex<Cursor>,
}

impl Drop for Dir {
    fn drop(&mut self) {
        unsafe { ffi::ceph_ll_releasedir(self.m.cm, self.cur.get_mut().unwrap().p) };
    }
}

/// Inode number and snapshot id: what makes an inode unique in CephFS.
pub type Vino = (u64, u64);

pub struct Found {
    pub inode: Inode,
    pub attr: Attr,
    pub vino: Vino,
}

fn time(t: &ffi::timespec) -> Time {
    Time { sec: t.tv_sec as i64, nsec: t.tv_nsec as u32 }
}

fn timespec(t: Time) -> ffi::timespec {
    ffi::timespec { tv_sec: t.sec as _, tv_nsec: t.nsec.min(999_999_999) as _ }
}

fn attr(s: &ffi::ceph_statx) -> Attr {
    Attr {
        ino: s.stx_ino,
        size: s.stx_size,
        blocks: s.stx_blocks,
        atime: time(&s.stx_atime),
        mtime: time(&s.stx_mtime),
        ctime: time(&s.stx_ctime),
        mode: s.stx_mode as u32,
        nlink: s.stx_nlink,
        uid: s.stx_uid,
        gid: s.stx_gid,
        rdev: s.stx_rdev as u32,
        blksize: s.stx_blksize,
    }
}

impl Mount {
    /// Run a call that returns a new inode reference and its attributes.
    fn found(
        self: &Arc<Self>,
        f: impl FnOnce(*mut *mut ffi::Inode, *mut ffi::ceph_statx) -> i32,
    ) -> Result<Found> {
        let mut p = ptr::null_mut();
        let mut stx = MaybeUninit::<ffi::ceph_statx>::zeroed();
        check(f(&mut p, stx.as_mut_ptr()) as i64)?;
        if p.is_null() {
            return Err(Error::from_raw_os_error(libc::EIO));
        }
        // Safe: zeroed is a valid value and libcephfs filled it in.
        let stx = unsafe { stx.assume_init() };
        Ok(Found {
            inode: Inode {
                m: self.clone(),
                p,
                kind: stx.stx_mode as u32 & libc::S_IFMT,
                snapshot: stx.stx_dev as u64 != NO_SNAPSHOT,
            },
            attr: attr(&stx),
            vino: (stx.stx_ino, stx.stx_dev as u64),
        })
    }

    pub fn root(self: &Arc<Self>) -> Result<Inode> {
        let mut p = ptr::null_mut();
        check(unsafe { ffi::ceph_ll_lookup_root(self.cm, &mut p) } as i64)?;
        Ok(Inode { m: self.clone(), p, kind: libc::S_IFDIR, snapshot: false })
    }

    /// Get back an inode that was let go of while `Inode::can_reopen`.
    pub fn reopen(self: &Arc<Self>, vino: Vino, kind: u32) -> Result<Inode> {
        let mut p = ptr::null_mut();
        let id = ffi::vinodeno_t { ino: ffi::inodeno_t { val: vino.0 }, snapid: ffi::snapid_t { val: vino.1 } };
        check(unsafe { ffi::ceph_ll_lookup_vino(self.cm, id, &mut p) } as i64)?;
        Ok(Inode { m: self.clone(), p, kind, snapshot: false })
    }

    pub fn sync(&self) -> Result<()> {
        check(unsafe { ffi::ceph_sync_fs(self.cm) } as i64).map(drop)
    }

    fn settle(&self, file: Closed) {
        let mut closed = self.closed.lock().unwrap();
        closed.push_back(file);
        let oldest = if closed.len() > MAX_CLOSED { closed.pop_front() } else { None };
        drop(closed);
        oldest.into_iter().for_each(|f| self.check_closed(f));
    }

    /// Wait until a closed file is written and see whether that worked.
    fn check_closed(&self, file: Closed) {
        // Safe: the handle is open until here, and with it goes the inode.
        let (sync, close) = unsafe {
            (ffi::ceph_ll_sync_inode(self.cm, file.inode, 1), ffi::ceph_ll_close(self.cm, file.watch))
        };
        if sync < 0 || close < 0 {
            lost(if close < 0 { close } else { sync });
        }
    }

    /// Check on the files that were closed a while ago, or on all of them.
    pub fn check_all_closed(&self, all: bool) {
        loop {
            let mut closed = self.closed.lock().unwrap();
            if !closed.front().is_some_and(|f| all || f.since.elapsed() >= SETTLE_TIME) {
                return;
            }
            let file = closed.pop_front();
            drop(closed);
            file.into_iter().for_each(|f| self.check_closed(f));
        }
    }
}

impl Inode {
    pub fn kind(&self) -> u32 {
        self.kind
    }

    pub fn is_dir(&self) -> bool {
        self.kind == libc::S_IFDIR
    }

    pub fn in_snapshot(&self) -> bool {
        self.snapshot
    }

    /// Whether nothing changes for the job if this is closed and later found
    /// again by its number.
    pub fn can_reopen(&self) -> bool {
        // By number, libcephfs would confuse it with the file as it is now.
        if self.snapshot {
            return false;
        }
        // Ceph forgets a deleted file once nobody has it open. What libcephfs has
        // cached may be from before that.
        let mut stx = MaybeUninit::<ffi::ceph_statx>::zeroed();
        let (want, root) = (ffi::CEPH_STATX_NLINK, self.m.root);
        let ret = unsafe { ffi::ceph_ll_getattr(self.m.cm, self.p, stx.as_mut_ptr(), want, NOFOLLOW, root) };
        if ret != 0 || unsafe { stx.assume_init() }.stx_nlink == 0 {
            return false;
        }
        !self.is_dir() || self.quota() == -libc::ENODATA
    }

    fn quota(&self) -> i32 {
        let name = c"ceph.quota".as_ptr();
        unsafe { ffi::ceph_ll_getxattr(self.m.cm, self.p, name, ptr::null_mut(), 0, self.m.root) }
    }

    /// Whether this is a directory with a quota. libcephfs enforces that only
    /// while it knows the directory, and does not look for it when it meets a
    /// file below.
    pub fn has_quota(&self) -> bool {
        self.is_dir() && !self.snapshot && self.quota() >= 0
    }

    /// The same for all that refer to one inode, and for no others.
    pub fn address(&self) -> usize {
        self.p as usize
    }

    /// Fail unless user `uid`, who is the job's, may read this. Only files and
    /// directories have contents that a permission to read could be about.
    pub fn check_readable(&self, uid: u32) -> Result<()> {
        if !matches!(self.kind, libc::S_IFREG | libc::S_IFDIR) {
            return Err(Error::from_raw_os_error(libc::ENODATA));
        }
        let attr = self.getattr()?.0;
        if attr.uid == uid {
            let readable = attr.mode & libc::S_IRUSR != 0;
            return if readable { Ok(()) } else { Err(Error::from_raw_os_error(libc::EACCES)) };
        }
        // For others there can be an ACL, which libcephfs knows how to read.
        if self.is_dir() { self.opendir().map(drop) } else { self.open(libc::O_RDONLY).map(drop) }
    }

    pub fn getattr(&self) -> Result<(Attr, Vino)> {
        let mut stx = MaybeUninit::<ffi::ceph_statx>::zeroed();
        let ret = unsafe {
            ffi::ceph_ll_getattr(self.m.cm, self.p, stx.as_mut_ptr(), WANT, NOFOLLOW, self.m.perm)
        };
        check(ret as i64)?;
        let stx = unsafe { stx.assume_init() };
        Ok((attr(&stx), (stx.stx_ino, stx.stx_dev as u64)))
    }

    pub fn setattr(&self, set: &SetAttr) -> Result<()> {
        // Safe: all-zero is a valid ceph_statx.
        let mut stx: ffi::ceph_statx = unsafe { MaybeUninit::zeroed().assume_init() };
        // libcephfs compares this with the whole present mode, type included.
        stx.stx_mode = (self.kind | set.mode & 0o7777) as u16;
        stx.stx_uid = set.uid;
        stx.stx_gid = set.gid;
        stx.stx_size = set.size;
        stx.stx_atime = timespec(set.atime);
        stx.stx_mtime = timespec(set.mtime);
        stx.stx_ctime = timespec(set.ctime);
        let mut mask = 0;
        for (ours, theirs) in [
            (SET_MODE, ffi::CEPH_SETATTR_MODE),
            (SET_UID, ffi::CEPH_SETATTR_UID),
            (SET_GID, ffi::CEPH_SETATTR_GID),
            (SET_SIZE, ffi::CEPH_SETATTR_SIZE),
            (SET_ATIME, ffi::CEPH_SETATTR_ATIME),
            (SET_MTIME, ffi::CEPH_SETATTR_MTIME),
            (SET_ATIME_NOW, ffi::CEPH_SETATTR_ATIME_NOW),
            (SET_MTIME_NOW, ffi::CEPH_SETATTR_MTIME_NOW),
            (SET_CTIME, ffi::CEPH_SETATTR_CTIME),
        ] {
            if set.valid & ours != 0 {
                mask |= theirs;
            }
        }
        let ret = unsafe { ffi::ceph_ll_setattr(self.m.cm, self.p, &mut stx, mask as i32, self.m.perm) };
        check(ret as i64).map(drop)
    }

    /// Change the size through a file opened for writing, whatever the mode of
    /// the file is by now.
    pub fn truncate(&self, file: &File, size: u64) -> Result<()> {
        if !file.writable || file.inode != self.p {
            return Err(Error::from_raw_os_error(libc::EACCES));
        }
        let mut stx: ffi::ceph_statx = unsafe { MaybeUninit::zeroed().assume_init() };
        stx.stx_size = size;
        let mask = ffi::CEPH_SETATTR_SIZE as i32;
        check(unsafe { ffi::ceph_ll_setattr(self.m.cm, self.p, &mut stx, mask, self.m.root) } as i64).map(drop)
    }

    pub fn lookup(&self, name: &CStr) -> Result<Found> {
        self.m.found(|out, stx| unsafe {
            ffi::ceph_ll_lookup(self.m.cm, self.p, name.as_ptr(), out, stx, WANT, NOFOLLOW, self.m.perm)
        })
    }

    pub fn readlink(&self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; libc::PATH_MAX as usize];
        let n = check(unsafe {
            ffi::ceph_ll_readlink(self.m.cm, self.p, buf.as_mut_ptr().cast(), buf.len(), self.m.perm)
        } as i64)?;
        buf.truncate(n as usize);
        Ok(buf)
    }

    pub fn symlink(&self, name: &CStr, target: &CStr) -> Result<Found> {
        self.m.found(|out, stx| unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_symlink(cm, self.p, name.as_ptr(), target.as_ptr(), out, stx, WANT, NOFOLLOW, perm)
        })
    }

    /// A device gets the number 0:0.
    pub fn mknod(&self, name: &CStr, mode: u32) -> Result<Found> {
        self.m.found(|out, stx| unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_mknod(cm, self.p, name.as_ptr(), mode as _, 0, out, stx, WANT, NOFOLLOW, perm)
        })
    }

    pub fn mkdir(&self, name: &CStr, mode: u32) -> Result<Found> {
        self.m.found(|out, stx| unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_mkdir(cm, self.p, name.as_ptr(), mode as _, out, stx, WANT, NOFOLLOW, perm)
        })
    }

    pub fn unlink(&self, name: &CStr) -> Result<()> {
        check(unsafe { ffi::ceph_ll_unlink(self.m.cm, self.p, name.as_ptr(), self.m.perm) } as i64).map(drop)
    }

    pub fn rmdir(&self, name: &CStr) -> Result<()> {
        check(unsafe { ffi::ceph_ll_rmdir(self.m.cm, self.p, name.as_ptr(), self.m.perm) } as i64).map(drop)
    }

    pub fn rename(&self, name: &CStr, to: &Inode, newname: &CStr) -> Result<()> {
        let ret = unsafe {
            ffi::ceph_ll_rename(self.m.cm, self.p, name.as_ptr(), to.p, newname.as_ptr(), self.m.perm)
        };
        check(ret as i64).map(drop)
    }

    pub fn link(&self, parent: &Inode, name: &CStr) -> Result<()> {
        check(unsafe { ffi::ceph_ll_link(self.m.cm, self.p, parent.p, name.as_ptr(), self.m.perm) } as i64)
            .map(drop)
    }

    pub fn open(&self, flags: i32) -> Result<File> {
        let mut p = ptr::null_mut();
        check(unsafe { ffi::ceph_ll_open(self.m.cm, self.p, flags, &mut p, self.m.perm) } as i64)?;
        File::new(&self.m, p, self.p, flags)
    }

    pub fn create(&self, name: &CStr, mode: u32, flags: i32) -> Result<(Found, File)> {
        let mut fh = ptr::null_mut();
        let found = self.m.found(|out, stx| unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            let mode = mode as _;
            ffi::ceph_ll_create(cm, self.p, name.as_ptr(), mode, flags, out, &mut fh, stx, WANT, NOFOLLOW, perm)
        })?;
        let file = File::new(&self.m, fh, found.inode.p, flags)?;
        Ok((found, file))
    }

    pub fn opendir(&self) -> Result<Dir> {
        let mut p = ptr::null_mut();
        check(unsafe { ffi::ceph_ll_opendir(self.m.cm, self.p, &mut p, self.m.perm) } as i64)?;
        Ok(Dir { m: self.m.clone(), cur: Mutex::new(Cursor { p, pos: Some(0), held: None }) })
    }

    pub fn statfs(&self) -> Result<Statfs> {
        let mut st = MaybeUninit::<ffi::statvfs>::zeroed();
        check(unsafe { ffi::ceph_ll_statfs(self.m.cm, self.p, st.as_mut_ptr()) } as i64)?;
        let st = unsafe { st.assume_init() };
        Ok(Statfs {
            bsize: st.f_bsize as u64,
            frsize: st.f_frsize as u64,
            blocks: st.f_blocks as u64,
            bfree: st.f_bfree as u64,
            bavail: st.f_bavail as u64,
            files: st.f_files as u64,
            ffree: st.f_ffree as u64,
            namemax: st.f_namemax as u64,
        })
    }

    /// Fill `buf` with the value; an empty `buf` asks for its size.
    pub fn getxattr(&self, name: &CStr, buf: &mut [u8]) -> Result<usize> {
        let n = check(unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_getxattr(cm, self.p, name.as_ptr(), buf.as_mut_ptr().cast(), buf.len(), perm)
        } as i64)?;
        Ok(n as usize)
    }

    pub fn listxattr(&self) -> Result<Vec<u8>> {
        let mut buf = vec![0u8; MAX_XATTR];
        let mut n = 0usize;
        check(unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_listxattr(cm, self.p, buf.as_mut_ptr().cast(), buf.len(), &mut n as *mut usize as _, perm)
        } as i64)?;
        buf.truncate(n);
        Ok(buf)
    }

    pub fn setxattr(&self, name: &CStr, value: &[u8], flags: i32) -> Result<()> {
        check(unsafe {
            let (cm, perm) = (self.m.cm, self.m.perm);
            ffi::ceph_ll_setxattr(cm, self.p, name.as_ptr(), value.as_ptr().cast(), value.len(), flags, perm)
        } as i64)
        .map(drop)
    }

    pub fn removexattr(&self, name: &CStr) -> Result<()> {
        check(unsafe { ffi::ceph_ll_removexattr(self.m.cm, self.p, name.as_ptr(), self.m.perm) } as i64)
            .map(drop)
    }
}

impl File {
    fn new(m: &Arc<Mount>, p: *mut ffi::Fh, inode: *mut ffi::Inode, flags: i32) -> Result<File> {
        let writable = flags & libc::O_ACCMODE != libc::O_RDONLY;
        let file = File {
            m: m.clone(),
            p,
            inode,
            writable,
            watch: Mutex::new(ptr::null_mut()),
            reported: AtomicI32::new(0),
        };
        if writable {
            *file.watch.lock().unwrap() = file.watcher();
        }
        Ok(file)
    }

    pub fn writable(&self) -> bool {
        self.writable
    }

    /// A second handle on the file, or null if there is no way to get one.
    fn watcher(&self) -> *mut ffi::Fh {
        // With O_DIRECTORY, libcephfs only pins the inode and asks the MDS for
        // nothing, but it has to know a path to the file. A deleted file has
        // none, and needs a real open. The mode may not allow the job that.
        for (flags, perm) in [(libc::O_DIRECTORY, self.m.perm), (libc::O_RDONLY, self.m.root)] {
            let mut p = ptr::null_mut();
            if unsafe { ffi::ceph_ll_open(self.m.cm, self.inode, flags, &mut p, perm) } == 0 {
                return p;
            }
        }
        ptr::null_mut()
    }

    /// The error, if any, of writes that were accepted since the last call.
    pub fn take_error(&self) -> Result<()> {
        if !self.writable {
            return Ok(());
        }
        let mut watch = self.watch.lock().unwrap();
        // The new handle first, so that no error falls in between.
        let old = std::mem::replace(&mut *watch, self.watcher());
        if old.is_null() {
            return Ok(());
        }
        check(unsafe { ffi::ceph_ll_close(self.m.cm, old) } as i64).map(drop).inspect_err(|e| self.note(e))
    }

    fn note(&self, e: &Error) {
        self.reported.store(e.raw_os_error().unwrap_or(0), Ordering::Relaxed);
    }

    /// # Safety
    /// `buf` must be valid for `len` bytes of writes.
    pub unsafe fn read(&self, off: i64, buf: *mut u8, len: usize) -> Result<u64> {
        check(ffi::ceph_ll_read(self.m.cm, self.p, off, len as u64, buf.cast()) as i64).map(|n| n as u64)
    }

    /// # Safety
    /// `buf` must be valid for `len` bytes of reads.
    ///
    /// An `off` of -1 writes to the end of a file opened with O_APPEND.
    pub unsafe fn write(&self, off: i64, buf: *const u8, len: usize) -> Result<u64> {
        check(ffi::ceph_ll_write(self.m.cm, self.p, off, len as u64, buf.cast()) as i64).map(|n| n as u64)
    }

    pub fn fsync(&self, datasync: bool) -> Result<()> {
        let now = check(unsafe { ffi::ceph_ll_fsync(self.m.cm, self.p, datasync as i32) } as i64);
        // That covers only what was still waiting to be written.
        let before = self.take_error();
        now.map(drop).inspect_err(|e| self.note(e)).and(before)
    }

    pub fn fallocate(&self, mode: i32, off: i64, len: i64) -> Result<()> {
        check(unsafe { ffi::ceph_ll_fallocate(self.m.cm, self.p, mode, off, len) } as i64).map(drop)
    }

    pub fn lseek(&self, off: i64, whence: i32) -> Result<u64> {
        check(unsafe { ffi::ceph_ll_lseek(self.m.cm, self.p, off, whence) } as i64).map(|n| n as u64)
    }
}

impl Dir {
    /// Entries from `off` on, up to `max` bytes of FUSE dirents.
    pub fn read(&self, off: u64, max: u32) -> Result<Vec<Dirent>> {
        let mut cur = self.cur.lock().unwrap();
        let mut held = cur.held.take();
        if cur.pos.take() != Some(off) {
            held = None;
            unsafe { ffi::ceph_seekdir(self.m.cm, cur.p, off as i64) };
        }
        let (mut out, mut used, mut next) = (Vec::new(), 0, off);
        loop {
            let entry = match held.take() {
                Some(entry) => Some(entry),
                None => match self.next(cur.p) {
                    Err(e) if out.is_empty() => return Err(e),
                    // The next read starts here, and gets the error.
                    Err(_) => return Ok(out),
                    Ok(entry) => entry,
                },
            };
            let Some(entry) = entry else { break };
            used += dirent_size(entry.name.len());
            if used > max {
                // Going back for it would make libcephfs ask the MDS again.
                cur.held = Some(entry);
                break;
            }
            next = entry.off;
            out.push(entry);
        }
        cur.pos = Some(next);
        Ok(out)
    }

    fn next(&self, p: *mut ffi::ceph_dir_result) -> Result<Option<Dirent>> {
        let mut de = MaybeUninit::<ffi::dirent>::zeroed();
        if check(unsafe { ffi::ceph_readdir_r(self.m.cm, p, de.as_mut_ptr()) } as i64)? == 0 {
            return Ok(None);
        }
        let de = unsafe { de.assume_init() };
        let name = unsafe { CStr::from_ptr(de.d_name.as_ptr()) }.to_bytes().to_vec();
        Ok(Some(Dirent { ino: de.d_ino, off: de.d_off as u64, kind: de.d_type as u32, name }))
    }
}
