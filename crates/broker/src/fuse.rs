//! Serves the directory as a FUSE filesystem on the host, without a router.
//!
//! Requests come from the host's kernel, and the mount itself is made by whoever
//! starts us: we only get the open /dev/fuse. Every operation still runs as the
//! job's user, whoever asks.

use crate::{outcome, serve};
use cephfs_proto::*;
use std::collections::HashMap;
use std::io::{self, Error};
use std::os::fd::{AsRawFd, OwnedFd};
use std::os::unix::thread::JoinHandleExt;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};
use std::{mem, ptr};

const IN_HEADER: usize = 40;
/// A write's header and arguments, which come before its data.
const WRITE_HEADER: usize = IN_HEADER + 40;
/// Room for that in front of a lane's buffer, keeping the buffer aligned.
const FRONT: usize = 4096;
/// Newest revision of the protocol that we know.
const MINOR: u32 = 38;
/// Marks the handle of a file opened with O_APPEND.
const APPEND: u64 = 1 << 62;
/// More lanes are added up to this many while all of them wait for Ceph, so that
/// one is free to hear of processes that are being killed.
const MOST_LANES: usize = 256;

/// Numbers from <linux/fuse.h>.
mod op {
    pub const LOOKUP: u32 = 1;
    pub const FORGET: u32 = 2;
    pub const GETATTR: u32 = 3;
    pub const SETATTR: u32 = 4;
    pub const READLINK: u32 = 5;
    pub const SYMLINK: u32 = 6;
    pub const MKNOD: u32 = 8;
    pub const MKDIR: u32 = 9;
    pub const UNLINK: u32 = 10;
    pub const RMDIR: u32 = 11;
    pub const RENAME: u32 = 12;
    pub const LINK: u32 = 13;
    pub const OPEN: u32 = 14;
    pub const READ: u32 = 15;
    pub const WRITE: u32 = 16;
    pub const STATFS: u32 = 17;
    pub const RELEASE: u32 = 18;
    pub const FSYNC: u32 = 20;
    pub const SETXATTR: u32 = 21;
    pub const GETXATTR: u32 = 22;
    pub const LISTXATTR: u32 = 23;
    pub const REMOVEXATTR: u32 = 24;
    pub const FLUSH: u32 = 25;
    pub const INIT: u32 = 26;
    pub const OPENDIR: u32 = 27;
    pub const READDIR: u32 = 28;
    pub const RELEASEDIR: u32 = 29;
    pub const FSYNCDIR: u32 = 30;
    pub const CREATE: u32 = 35;
    pub const INTERRUPT: u32 = 36;
    pub const BATCH_FORGET: u32 = 42;
    pub const FALLOCATE: u32 = 43;
    pub const LSEEK: u32 = 46;
}

mod init {
    pub const ASYNC_READ: u32 = 1 << 0;
    pub const ATOMIC_O_TRUNC: u32 = 1 << 3;
    pub const BIG_WRITES: u32 = 1 << 5;
    pub const AUTO_INVAL_DATA: u32 = 1 << 12;
    pub const ASYNC_DIO: u32 = 1 << 15;
    pub const PARALLEL_DIROPS: u32 = 1 << 18;
    pub const HANDLE_KILLPRIV: u32 = 1 << 19;
    pub const MAX_PAGES: u32 = 1 << 22;
    pub const HANDLE_KILLPRIV_V2: u32 = 1 << 28;
}

const DIRECT_IO: u32 = 1 << 0;
const NOFLUSH: u32 = 1 << 5;

fn err<T>(errno: i32) -> io::Result<T> {
    Err(Error::from_raw_os_error(errno))
}

/// Takes a request apart. The kernel sends what it says it does; a request that
/// is too short still must not take us down.
struct Fields<'a>(&'a [u8]);

impl<'a> Fields<'a> {
    fn take(&mut self, n: usize) -> io::Result<&'a [u8]> {
        if self.0.len() < n {
            return err(libc::EINVAL);
        }
        let (head, rest) = self.0.split_at(n);
        self.0 = rest;
        Ok(head)
    }

    fn u32(&mut self) -> io::Result<u32> {
        Ok(u32::from_ne_bytes(self.take(4)?.try_into().unwrap()))
    }

    fn u64(&mut self) -> io::Result<u64> {
        Ok(u64::from_ne_bytes(self.take(8)?.try_into().unwrap()))
    }

    fn name(&mut self) -> io::Result<Vec<u8>> {
        let Some(end) = self.0.iter().position(|b| *b == 0) else { return err(libc::EINVAL) };
        let name = self.take(end)?.to_vec();
        self.take(1)?;
        Ok(name)
    }
}

/// Builds an answer.
#[derive(Default)]
struct Answer(Vec<u8>);

impl Answer {
    fn u16(mut self, v: u16) -> Self {
        self.0.extend(v.to_ne_bytes());
        self
    }

    fn u32(mut self, v: u32) -> Self {
        self.0.extend(v.to_ne_bytes());
        self
    }

    fn u64(mut self, v: u64) -> Self {
        self.0.extend(v.to_ne_bytes());
        self
    }

    fn zeros(mut self, n: usize) -> Self {
        self.0.resize(self.0.len() + n, 0);
        self
    }

    fn attr(self, a: &Attr) -> Self {
        self.u64(a.ino).u64(a.size).u64(a.blocks)
            .u64(a.atime.sec as u64).u64(a.mtime.sec as u64).u64(a.ctime.sec as u64)
            .u32(a.atime.nsec).u32(a.mtime.nsec).u32(a.ctime.nsec)
            .u32(a.mode).u32(a.nlink).u32(a.uid).u32(a.gid).u32(a.rdev).u32(a.blksize).u32(0)
    }

    fn entry(self, node: u64, attr: &Attr, valid: Duration) -> Self {
        let (sec, nsec) = (valid.as_secs(), valid.subsec_nanos());
        self.u64(node).u64(0).u64(sec).u64(sec).u32(nsec).u32(nsec).attr(attr)
    }

    fn opened(self, fh: u64, flags: u32) -> Self {
        self.u64(fh).u32(flags).u32(0)
    }
}

fn dirents(list: Vec<Dirent>, max: usize) -> Vec<u8> {
    let mut out = Answer::default();
    for d in list {
        if out.0.len() + dirent_size(d.name.len()) as usize > max {
            break;
        }
        out = out.u64(d.ino).u64(d.off).u32(d.name.len() as u32).u32(d.kind);
        out.0.extend(&d.name);
        let pad = out.0.len().next_multiple_of(8) - out.0.len();
        out = out.zeros(pad);
    }
    out.0
}

enum Payload {
    Bytes(Vec<u8>),
    /// This much at the end of the lane's buffer.
    Data(usize),
}

/// What to undo if nobody takes the answer.
#[derive(Default)]
struct Given {
    node: Option<u64>,
    fh: Option<u64>,
}

struct Pending {
    since: Instant,
    /// When the kernel said that the process got a signal.
    interrupted: Option<Instant>,
    /// It was told that we gave up.
    answered: bool,
    changes: bool,
}

pub struct Session {
    fd: OwnedFd,
    broker: Arc<serve::Broker>,
    /// The job's user, who besides root is the only one served.
    uid: u32,
    valid: Duration,
    direct_io: bool,
    patience: Duration,
    /// Shut down when the filesystem is unmounted everywhere.
    ended: OwnedFd,
    stopping: AtomicBool,
    busy: AtomicUsize,
    pending: Mutex<HashMap<u64, Pending>>,
    lanes: Mutex<Vec<JoinHandle<()>>>,
}

pub struct Settings {
    pub uid: u32,
    pub valid: Duration,
    pub direct_io: bool,
    /// How long a process that got a signal still waits for Ceph.
    pub patience: Duration,
}

/// A lane's memory: serve::Buf with FRONT bytes before it.
struct Memory(*mut u8);
// Safe: only its lane uses it.
unsafe impl Send for Memory {}

impl Memory {
    fn new() -> io::Result<Memory> {
        let (prot, flags) = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_PRIVATE | libc::MAP_ANONYMOUS);
        match unsafe { libc::mmap(ptr::null_mut(), FRONT + LANE_BUF, prot, flags, -1, 0) } {
            libc::MAP_FAILED => Err(Error::last_os_error()),
            p => Ok(Memory(p.cast())),
        }
    }

    fn buf(&self) -> serve::Buf {
        serve::Buf(unsafe { self.0.add(FRONT) })
    }

    /// Where to read a request, so that a write's data starts the buffer.
    fn start(&self) -> *mut u8 {
        unsafe { self.0.add(FRONT - WRITE_HEADER) }
    }
}

impl Drop for Memory {
    fn drop(&mut self) {
        unsafe { libc::munmap(self.0.cast(), FRONT + LANE_BUF) };
    }
}

extern "C" fn woken(_: libc::c_int) {}

impl Session {
    /// Start serving. The other end of `ended` hears when the mount is gone.
    pub fn start(fd: OwnedFd, broker: Arc<serve::Broker>, set: Settings, lanes: usize, ended: OwnedFd) -> io::Result<Arc<Session>> {
        unsafe {
            // Only to interrupt a read, so without SA_RESTART.
            let mut act: libc::sigaction = mem::zeroed();
            act.sa_sigaction = woken as extern "C" fn(libc::c_int) as usize;
            if libc::sigaction(libc::SIGUSR1, &act, ptr::null_mut()) < 0 {
                return Err(Error::last_os_error());
            }
        }
        let session = Arc::new(Session {
            fd,
            broker,
            uid: set.uid,
            valid: set.valid,
            direct_io: set.direct_io,
            patience: set.patience,
            ended,
            stopping: AtomicBool::new(false),
            busy: AtomicUsize::new(0),
            pending: Mutex::default(),
            lanes: Mutex::default(),
        });
        for _ in 0..lanes {
            session.add_lane()?;
        }
        Ok(session)
    }

    fn add_lane(self: &Arc<Self>) -> io::Result<()> {
        let (memory, session) = (Memory::new()?, self.clone());
        let lane = thread::Builder::new().spawn(move || session.lane(memory))?;
        self.lanes.lock().unwrap().push(lane);
        Ok(())
    }

    /// To be called about once a second.
    pub fn tick(self: &Arc<Self>) {
        let mut stuck = false;
        for (unique, p) in self.pending.lock().unwrap().iter_mut() {
            stuck |= p.since.elapsed() > Duration::from_secs(1);
            if !p.answered && p.interrupted.is_some_and(|t| t.elapsed() >= self.patience) {
                // A process cannot even be killed while it waits for us.
                p.answered = true;
                let _ = self.send(*unique, libc::EINTR, &[]);
                eprintln!("cephfs-broker: a process got a signal and did not wait for Ceph any longer");
                if p.changes {
                    outcome::failed("a change was given up on, as Ceph did not answer");
                }
            }
        }
        let lanes = self.lanes.lock().unwrap().len();
        if stuck && self.busy.load(Ordering::Relaxed) >= lanes && lanes < MOST_LANES {
            if let Err(e) = self.add_lane() {
                eprintln!("cephfs-broker: cannot start another thread: {e}");
            }
        }
    }

    /// Serve nobody from now on. Whoever still waits or asks gets ENOTCONN.
    pub fn stop(&self) -> io::Result<()> {
        self.stopping.store(true, Ordering::SeqCst);
        // Those that wait for Ceph do not hold the device; the others must let go.
        let start = Instant::now();
        loop {
            let lanes = self.lanes.lock().unwrap();
            let left: Vec<_> = lanes.iter().filter(|l| !l.is_finished()).collect();
            if left.len() <= self.busy.load(Ordering::SeqCst) || start.elapsed() > Duration::from_secs(5) {
                break;
            }
            for lane in left {
                unsafe { libc::pthread_kill(lane.as_pthread_t(), libc::SIGUSR1) };
            }
            drop(lanes);
            thread::sleep(Duration::from_millis(10));
        }
        // Closes the device under the same number, which ends the connection.
        let (nobody, _) = sock::pair()?;
        if unsafe { libc::dup3(nobody.as_raw_fd(), self.fd.as_raw_fd(), libc::O_CLOEXEC) } < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    /// Wait for what Ceph was already asked to do.
    pub fn join(&self) {
        let lanes = mem::take(&mut *self.lanes.lock().unwrap());
        for lane in lanes {
            let _ = lane.join();
        }
    }

    fn send(&self, unique: u64, errno: i32, parts: &[&[u8]]) -> io::Result<()> {
        let len = 16 + parts.iter().map(|p| p.len()).sum::<usize>();
        let head = Answer::default().u32(len as u32).u32(-errno as u32).u64(unique).0;
        let iov: Vec<_> = [&head[..]].iter().chain(parts)
            .map(|p| libc::iovec { iov_base: p.as_ptr() as *mut _, iov_len: p.len() })
            .collect();
        if unsafe { libc::writev(self.fd.as_raw_fd(), iov.as_ptr(), iov.len() as i32) } < 0 {
            return Err(Error::last_os_error());
        }
        Ok(())
    }

    fn lane(self: Arc<Self>, memory: Memory) {
        let (start, buf) = (memory.start(), memory.buf());
        while !self.stopping.load(Ordering::SeqCst) {
            let n = unsafe { libc::read(self.fd.as_raw_fd(), start.cast(), WRITE_HEADER + LANE_BUF) };
            if n < 0 {
                match Error::last_os_error().raw_os_error() {
                    // The last is for a request that was taken back.
                    Some(libc::EINTR | libc::EAGAIN | libc::ENOENT) => continue,
                    e => {
                        if e != Some(libc::ENODEV) && !self.stopping.load(Ordering::SeqCst) {
                            outcome::failed(&format!("cannot read requests: {}", Error::from_raw_os_error(e.unwrap_or(0))));
                        }
                        break;
                    }
                }
            }
            if n == 0 {
                break;
            }
            // Safe: the kernel filled in this much, and nothing writes there
            // until the request is done, except `handle` for a read, whose
            // fields have been copied by then.
            let request = unsafe { std::slice::from_raw_parts(start, n as usize) };
            self.request(request, &buf);
        }
        // Unmounted everywhere, unless we are stopping anyway.
        unsafe { libc::shutdown(self.ended.as_raw_fd(), libc::SHUT_RDWR) };
    }

    fn request(&self, request: &[u8], buf: &serve::Buf) {
        let mut f = Fields(request);
        let head = (|| {
            let (_len, op, unique, node, uid) = (f.u32()?, f.u32()?, f.u64()?, f.u64()?, f.u32()?);
            f.take(12)?;
            io::Result::Ok((op, unique, node, uid))
        })();
        let Ok((op, unique, node, uid)) = head else {
            outcome::failed("the kernel sent an incomplete request");
            return;
        };
        match op {
            op::FORGET => {
                let nodes = f.u64().map(|count| vec![(node, count)]).unwrap_or_default();
                self.broker.handle(Request::Forget { nodes }, buf);
            }
            op::BATCH_FORGET => {
                let count = f.u32().unwrap_or(0);
                let _ = f.u32();
                let nodes = (0..count).map_while(|_| Some((f.u64().ok()?, f.u64().ok()?))).collect();
                self.broker.handle(Request::Forget { nodes }, buf);
            }
            op::INTERRUPT => {
                let known = f.u64().ok().is_some_and(|of| {
                    let mut pending = self.pending.lock().unwrap();
                    pending.get_mut(&of).map(|p| p.interrupted.get_or_insert_with(Instant::now)).is_some()
                });
                if !known {
                    // Done by now, or not begun: then the kernel says so again.
                    let _ = self.send(unique, libc::EAGAIN, &[]);
                }
            }
            _ => {
                self.busy.fetch_add(1, Ordering::SeqCst);
                let p = Pending { since: Instant::now(), interrupted: None, answered: false, changes: changes(op) };
                self.pending.lock().unwrap().insert(unique, p);
                let mut given = Given::default();
                // The kernel's own threads are root, or nobody in particular.
                let result = if [0, self.uid, u32::MAX].contains(&uid) {
                    self.serve(op, node, f, buf, &mut given)
                } else {
                    err(libc::EACCES)
                };
                self.finish(unique, result, buf, given);
                self.busy.fetch_sub(1, Ordering::SeqCst);
            }
        }
    }

    fn finish(&self, unique: u64, result: io::Result<Payload>, buf: &serve::Buf, given: Given) {
        let gave_up = self.pending.lock().unwrap().remove(&unique).is_some_and(|p| p.answered);
        let sent = if gave_up {
            err(libc::ENOENT)
        } else {
            match &result {
                Ok(Payload::Bytes(b)) => self.send(unique, 0, &[b]),
                // Safe: the end of the buffer, which nobody else uses now.
                Ok(Payload::Data(n)) => self.send(unique, 0, &[unsafe { std::slice::from_raw_parts(buf.0.add(LANE_BUF - n), *n) }]),
                Err(e) => self.send(unique, e.raw_os_error().unwrap_or(libc::EIO), &[]),
            }
        };
        let Err(e) = sent else { return };
        // Nobody waits for it any more, which a killed process is a reason for.
        if let Some(fh) = given.fh {
            self.broker.handle(Request::Release { fh }, buf);
        }
        if let Some(node) = given.node {
            self.broker.handle(Request::Forget { nodes: vec![(node, 1)] }, buf);
        }
        let expected = matches!(e.raw_os_error(), Some(libc::ENOENT | libc::ENODEV));
        if !expected && !self.stopping.load(Ordering::SeqCst) {
            outcome::failed(&format!("cannot reply: {e}"));
        }
    }

    fn ask(&self, request: Request, buf: &serve::Buf) -> io::Result<Reply> {
        match self.broker.handle(request, buf) {
            Reply::Err(errno) => err(errno),
            reply => Ok(reply),
        }
    }

    fn serve(&self, op: u32, node: u64, mut f: Fields, buf: &serve::Buf, given: &mut Given) -> io::Result<Payload> {
        let request = match op {
            op::INIT => return self.init(f),
            op::LOOKUP => Request::Lookup { parent: node, name: f.name()? },
            op::GETATTR => Request::Getattr { node },
            op::SETATTR => {
                let (valid, _) = (f.u32()?, f.u32()?);
                let (fh, size, _) = (f.u64()?, f.u64()?, f.u64()?);
                let secs = [f.u64()?, f.u64()?, f.u64()?];
                let nsecs = [f.u32()?, f.u32()?, f.u32()?];
                let (mode, _, uid, gid) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
                let time = |i: usize| Time { sec: secs[i] as i64, nsec: nsecs[i] };
                let set = SetAttr {
                    valid: setattr_mask(valid), mode, uid, gid, size, atime: time(0), mtime: time(1), ctime: time(2),
                };
                Request::Setattr { node, set, fh: (valid & 1 << 6 != 0).then_some(fh & !APPEND) }
            }
            op::READLINK => Request::Readlink { node },
            op::SYMLINK => {
                let name = f.name()?;
                Request::Symlink { parent: node, name, target: f.name()? }
            }
            op::MKNOD => {
                let (mode, _rdev, _umask, _) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
                if mode & libc::S_IFMT == libc::S_IFCHR {
                    return err(libc::EPERM);
                }
                Request::Mknod { parent: node, name: f.name()?, mode }
            }
            op::MKDIR => {
                let (mode, _umask) = (f.u32()?, f.u32()?);
                Request::Mkdir { parent: node, name: f.name()?, mode }
            }
            op::UNLINK => Request::Unlink { parent: node, name: f.name()? },
            op::RMDIR => Request::Rmdir { parent: node, name: f.name()? },
            op::RENAME => {
                let (newparent, name) = (f.u64()?, f.name()?);
                Request::Rename { parent: node, name, newparent, newname: f.name()? }
            }
            op::LINK => Request::Link { node: f.u64()?, newparent: node, newname: f.name()? },
            op::OPEN => {
                let flags = f.u32()?;
                let Reply::Handle(fh) = self.ask(Request::Open { node, flags }, buf)? else { return err(libc::EIO) };
                given.fh = Some(fh);
                let (fh, options) = self.opened(fh, flags);
                return Ok(Payload::Bytes(Answer::default().opened(fh, options).0));
            }
            op::CREATE => {
                let (flags, mode, _umask, _) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
                let request = Request::Create { parent: node, name: f.name()?, mode, flags };
                let Reply::Created { node, attr, fh } = self.ask(request, buf)? else { return err(libc::EIO) };
                *given = Given { node: Some(node), fh: Some(fh) };
                let (fh, options) = self.opened(fh, flags);
                return Ok(Payload::Bytes(Answer::default().entry(node, &attr, self.valid).opened(fh, options).0));
            }
            op::READ => {
                let (fh, off, len) = (f.u64()?, f.u64()?, f.u32()?.min(LANE_BUF as u32));
                return match self.ask(Request::Read { fh: fh & !APPEND, off, len }, buf)? {
                    Reply::Count(n) if n <= len as u64 => Ok(Payload::Data(n as usize)),
                    _ => err(libc::EIO),
                };
            }
            op::WRITE => {
                let (fh, off, len, how, _) = (f.u64()?, f.u64()?, f.u32()?, f.u32()?, f.u64()?);
                let (flags, _) = (f.u32()?, f.u32()?);
                if f.0.len() != len as usize {
                    return err(libc::EINVAL);
                }
                // Written back from a mapping, so its place is already known.
                let delayed = how & 1 != 0;
                let append = fh & APPEND != 0 && flags as i32 & libc::O_APPEND != 0 && !delayed;
                let request = Request::Write { fh: fh & !APPEND, off, len, append, delayed };
                let Reply::Count(n) = self.ask(request, buf)? else { return err(libc::EIO) };
                return Ok(Payload::Bytes(Answer::default().u32(n as u32).u32(0).0));
            }
            op::STATFS => Request::Statfs { node },
            op::RELEASE | op::RELEASEDIR => Request::Release { fh: f.u64()? & !APPEND },
            op::FSYNC => {
                let (fh, how) = (f.u64()?, f.u32()?);
                Request::Fsync { fh: fh & !APPEND, datasync: how & 1 != 0 }
            }
            op::FSYNCDIR => Request::Syncfs,
            op::FLUSH => Request::Flush { fh: f.u64()? & !APPEND },
            op::SETXATTR => {
                let (size, flags, name) = (f.u32()?, f.u32()?, f.name()?);
                Request::Setxattr { node, name, value: f.take(size as usize)?.to_vec(), flags }
            }
            op::GETXATTR => {
                let (size, _, name) = (f.u32()?, f.u32()?, f.name()?);
                Request::Getxattr { node, name, size }
            }
            op::LISTXATTR => Request::Listxattr { node, size: f.u32()? },
            op::REMOVEXATTR => Request::Removexattr { node, name: f.name()? },
            op::OPENDIR => Request::Opendir { node },
            op::READDIR => {
                let (fh, off, max) = (f.u64()?, f.u64()?, f.u32()?);
                let Reply::Dirents(list) = self.ask(Request::Readdir { fh, off, max }, buf)? else { return err(libc::EIO) };
                return Ok(Payload::Bytes(dirents(list, max as usize)));
            }
            op::FALLOCATE => {
                let (fh, off, len, mode) = (f.u64()?, f.u64()?, f.u64()?, f.u32()?);
                Request::Fallocate { fh: fh & !APPEND, mode, off, len }
            }
            op::LSEEK => {
                let (fh, off, whence) = (f.u64()?, f.u64()?, f.u32()?);
                let Reply::Count(n) = self.ask(Request::Lseek { fh: fh & !APPEND, off, whence }, buf)? else {
                    return err(libc::EIO);
                };
                return Ok(Payload::Bytes(Answer::default().u64(n).0));
            }
            // The kernel does without: locks are then kept on this machine.
            _ => return err(libc::ENOSYS),
        };
        let answer = Answer::default();
        Ok(Payload::Bytes(match self.ask(request, buf)? {
            Reply::Ok => answer.0,
            Reply::Entry { node, attr } => {
                given.node = Some(node);
                answer.entry(node, &attr, self.valid).0
            }
            Reply::Attr(attr) => {
                answer.u64(self.valid.as_secs()).u32(self.valid.subsec_nanos()).u32(0).attr(&attr).0
            }
            Reply::Handle(fh) => {
                given.fh = Some(fh);
                answer.opened(fh, 0).0
            }
            // The size of an attribute or a list of them.
            Reply::Count(n) => answer.u32(n as u32).u32(0).0,
            Reply::Bytes(b) => b,
            Reply::Statfs(s) => {
                answer.u64(s.blocks).u64(s.bfree).u64(s.bavail).u64(s.files).u64(s.ffree)
                    .u32(s.bsize as u32).u32(s.namemax as u32).u32(s.frsize as u32).zeros(28).0
            }
            _ => return err(libc::EIO),
        }))
    }

    fn init(&self, mut f: Fields) -> io::Result<Payload> {
        let (major, minor, readahead, offered) = (f.u32()?, f.u32()?, f.u32()?, f.u32()?);
        if major != 7 || minor < 31 {
            outcome::failed(&format!("the kernel speaks FUSE {major}.{minor}, which is not supported"));
            return err(libc::EPROTO);
        }
        let mut flags = offered & (init::ASYNC_READ | init::ATOMIC_O_TRUNC | init::BIG_WRITES | init::AUTO_INVAL_DATA
            | init::ASYNC_DIO | init::PARALLEL_DIROPS | init::MAX_PAGES);
        // Ceph takes away setuid bits itself. The second version also spares a
        // question about capabilities before every write.
        flags |= match offered & init::HANDLE_KILLPRIV_V2 {
            0 => offered & init::HANDLE_KILLPRIV,
            v2 => v2,
        };
        let page = unsafe { libc::sysconf(libc::_SC_PAGESIZE) } as usize;
        Ok(Payload::Bytes(
            Answer::default().u32(7).u32(minor.min(MINOR)).u32(readahead).u32(flags)
                // Requests nobody waits for: how many at once, and when to slow down.
                .u16(64).u16(48)
                .u32(LANE_BUF as u32).u32(1)
                .u16((LANE_BUF / page) as u16).u16(0)
                .zeros(32).0,
        ))
    }

    /// The kernel's handle and options for a file opened with `flags`.
    fn opened(&self, fh: u64, flags: u32) -> (u64, u32) {
        let flags = flags as i32;
        let mut options = if self.direct_io { DIRECT_IO } else { 0 };
        if flags & libc::O_ACCMODE == libc::O_RDONLY {
            return (fh, options | NOFLUSH);
        }
        if flags & libc::O_APPEND == 0 {
            return (fh, options);
        }
        // Another machine may have moved the end of the file, so the kernel
        // cannot know which page of its cache an append belongs in.
        options |= DIRECT_IO;
        (fh | APPEND, options)
    }
}

/// Whether giving up on this leaves it unknown what is in Ceph.
fn changes(op: u32) -> bool {
    matches!(op, op::SETATTR | op::SYMLINK | op::MKNOD | op::MKDIR | op::UNLINK | op::RMDIR | op::RENAME | op::LINK
        | op::WRITE | op::CREATE | op::FSYNC | op::FSYNCDIR | op::FLUSH | op::SETXATTR | op::REMOVEXATTR | op::FALLOCATE)
}

/// From the kernel's FATTR_ bits to ours.
fn setattr_mask(valid: u32) -> u32 {
    [(0, SET_MODE), (1, SET_UID), (2, SET_GID), (3, SET_SIZE), (4, SET_ATIME), (5, SET_MTIME), (7, SET_ATIME_NOW),
     (8, SET_MTIME_NOW), (10, SET_CTIME)]
        .iter().filter(|(bit, _)| valid & 1 << bit != 0).fold(0, |mask, (_, ours)| mask | ours)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn answers_have_the_sizes_the_kernel_checks() {
        let attr = Attr::default();
        assert_eq!(Answer::default().attr(&attr).0.len(), 88);
        assert_eq!(Answer::default().entry(1, &attr, Duration::from_secs(1)).0.len(), 128);
        assert_eq!(Answer::default().opened(1, 0).0.len(), 16);
    }

    #[test]
    fn listings_are_padded_and_fit() {
        let entry = |name: &str| Dirent { ino: 1, off: 1, kind: 8, name: name.into() };
        let list = || vec![entry("a"), entry("12345678")];
        assert_eq!(dirents(list(), 4096).len(), 32 + 32);
        assert_eq!(dirents(list(), 63).len(), 32);
    }

    #[test]
    fn short_requests_are_refused() {
        let mut f = Fields(b"abc");
        assert!(f.name().is_err() && f.u32().is_err());
        let mut f = Fields(b"abc\0d\0");
        assert_eq!((f.name().unwrap(), f.name().unwrap()), (b"abc".to_vec(), b"d".to_vec()));
        assert!(f.name().is_err());
    }

    #[test]
    fn attributes_to_set_are_translated() {
        assert_eq!(setattr_mask(1 << 3 | 1 << 6 | 1 << 8 | 1 << 11), SET_SIZE | SET_MTIME_NOW);
    }
}
