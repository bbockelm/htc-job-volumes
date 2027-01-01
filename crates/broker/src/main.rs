//! Holds one job's CephFS mount and Ceph key.
//!
//! Identity and root come from the command line, given by whoever starts the
//! job. The peer on the socket can only name nodes it was handed.

mod ceph;
mod confine;
mod fuse;
mod outcome;
mod serve;

use cephfs_proto::{sock, Hello, MountFlags, Request, LANE_BUF, MAX_LANES, MAX_MSG, SOCKET_NAME, VERSION};
use clap::Parser;
use std::ffi::CString;
use std::io::{self, Error, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::os::unix::net::UnixDatagram;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc};
use std::time::{Duration, Instant};
use std::{mem, process, ptr, thread};

/// Seconds to wait for an unmount with nothing left to write.
const UNMOUNT_TIMEOUT: u64 = 20;
/// Seconds that a router which is just exiting gets to finish.
const LEAVE_TIMEOUT: i32 = 5;

type Fallible<T> = Result<T, String>;

#[derive(Parser)]
#[command(version, about = "Serve one job's CephFS directory to virtiofsd-ceph, or as a FUSE filesystem")]
struct Opt {
    /// Placeholder directory; the socket is created inside it
    #[arg(long)]
    placeholder: PathBuf,
    /// Serve a FUSE filesystem on this host: whoever connects to the socket hands
    /// over the open /dev/fuse that they mounted
    #[arg(long, conflicts_with = "peer_uid")]
    fuse: bool,
    /// User ID every operation runs as
    #[arg(long)]
    uid: u32,
    /// Group ID every operation runs as
    #[arg(long)]
    gid: u32,
    /// Supplementary group IDs
    #[arg(long, value_delimiter = ',')]
    groups: Vec<u32>,
    /// CephFS directory to serve
    #[arg(long)]
    root: String,
    /// Serve only this directory below the root; the job's user must be allowed
    /// to pass through the directories above it
    #[arg(long)]
    path: Option<String>,
    /// Hide what the job's user cannot read as one of these from the top of the
    /// served directory: user, group, world, joined by "+"
    #[arg(long)]
    show: Option<serve::Show>,
    /// Existing file to write "ok" to once everything the job did is in Ceph,
    /// or else what went wrong
    #[arg(long)]
    report: Option<PathBuf>,
    /// Report a failure if told to stop while the router is still connected, or
    /// the FUSE filesystem still mounted
    #[arg(long)]
    must_be_unused: bool,
    /// Refuse all changes
    #[arg(long)]
    read_only: bool,
    /// Show no setuid or setgid programs
    #[arg(long)]
    nosuid: bool,
    /// Show device files as files of no device
    #[arg(long)]
    nodev: bool,
    /// Show no file as executable
    #[arg(long)]
    noexec: bool,

    /// Ceph client name, without the "client." prefix
    #[arg(long)]
    id: String,
    /// Keyring holding that client's key
    #[arg(long)]
    keyring: PathBuf,
    #[arg(long, default_value = "/etc/ceph/ceph.conf")]
    conf: String,
    /// CephFS filesystem name
    #[arg(long)]
    fs: Option<String>,
    /// Extra Ceph client option, as name=value
    #[arg(long = "ceph-option")]
    ceph_options: Vec<String>,

    /// Unprivileged user ID the broker itself runs as; must not be the job's
    #[arg(long)]
    run_as_uid: u32,
    #[arg(long)]
    run_as_gid: u32,
    /// User ID the router must have. If that is not root, the placeholder and the
    /// socket are given to that user
    #[arg(long, default_value_t = 0)]
    peer_uid: u32,

    /// Seconds to wait for the router before giving up; 0 waits forever
    #[arg(long, default_value_t = 600)]
    connect_timeout: u64,

    /// With --fuse: seconds after which a process that got a signal, such as
    /// SIGKILL, no longer waits for Ceph to answer
    #[arg(long, default_value_t = 30)]
    interrupt_timeout: u64,

    /// Requests served at once
    #[arg(long, default_value_t = 16)]
    lanes: usize,
    /// How long the guest may cache names and attributes
    #[arg(long, default_value_t = 1000)]
    cache_timeout_ms: u32,
    /// Bypass the guest page cache
    #[arg(long)]
    direct_io: bool,
    /// Files, directories and links the guest may remember. Each takes about 100
    /// bytes; the default is just below where the tables double again
    #[arg(long, default_value_t = 14_000_000)]
    max_nodes: usize,
    /// How many of those to keep open in libcephfs, at 2-3 KB each. The others
    /// are opened again when they are used
    #[arg(long, default_value_t = 250_000)]
    max_open_nodes: usize,
    #[arg(long, default_value_t = 65_536)]
    max_handles: usize,
    /// Directories open at once; each holds part of its listing in memory
    #[arg(long, default_value_t = 1024)]
    max_dirs: usize,
    /// Seconds to spend on writing back data and unmounting before giving up
    #[arg(long, default_value_t = 300)]
    stop_timeout: u64,
}

fn read_key(path: &Path, id: &str) -> Fallible<String> {
    let text = std::fs::read_to_string(path).map_err(|e| format!("cannot read {}: {e}", path.display()))?;
    parse_key(&text, id).ok_or_else(|| format!("no key for client.{id} in {}", path.display()))
}

fn parse_key(text: &str, id: &str) -> Option<String> {
    let section = format!("[client.{id}]");
    let mut inside = false;
    for line in text.lines().map(str::trim) {
        if line.starts_with('[') {
            inside = line == section;
        } else if inside {
            if let Some((name, value)) = line.split_once('=') {
                if name.trim() == "key" {
                    return Some(value.trim().to_string());
                }
            }
        }
    }
    None
}

/// Bind, but do not listen yet: connections are refused until the mount works.
fn bind(dir: &Path) -> Fallible<OwnedFd> {
    let meta = std::fs::symlink_metadata(dir).map_err(|e| format!("{}: {e}", dir.display()))?;
    let me = unsafe { libc::geteuid() };
    if !meta.is_dir() || meta.uid() != me || meta.mode() & 0o022 != 0 {
        return Err(format!("{} must be a directory only we can write to", dir.display()));
    }
    let path = dir.join(SOCKET_NAME);
    let _ = std::fs::remove_file(&path);
    let bound = (|| {
        let fd = sock::seqpacket()?;
        let (addr, len) = sock::address(path.as_os_str().as_bytes())?;
        let old = unsafe { libc::umask(0o177) };
        let ret = unsafe { libc::bind(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) };
        let e = Error::last_os_error();
        unsafe { libc::umask(old) };
        if ret < 0 {
            return Err(e);
        }
        Ok(fd)
    })();
    bound.map_err(|e: Error| format!("cannot bind {}: {e}", path.display()))
}

fn accept(
    listener: &OwnedFd,
    signals: &OwnedFd,
    peer_uid: u32,
    timeout: Option<Duration>,
) -> io::Result<Option<OwnedFd>> {
    // One deadline, however many strangers connect meanwhile.
    let deadline = timeout.map(|t| Instant::now() + t);
    loop {
        if !wait(listener, signals, deadline)? {
            return Ok(None);
        }
        let fd = unsafe {
            libc::accept4(listener.as_raw_fd(), ptr::null_mut(), ptr::null_mut(), libc::SOCK_CLOEXEC)
        };
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let conn = unsafe { OwnedFd::from_raw_fd(fd) };
        let mut cred: libc::ucred = unsafe { mem::zeroed() };
        let mut len = mem::size_of::<libc::ucred>() as libc::socklen_t;
        let ret = unsafe {
            let cred = (&mut cred as *mut libc::ucred).cast();
            libc::getsockopt(fd, libc::SOL_SOCKET, libc::SO_PEERCRED, cred, &mut len)
        };
        if ret < 0 {
            return Err(Error::last_os_error());
        }
        if cred.uid == peer_uid {
            return Ok(Some(conn));
        }
        eprintln!("cephfs-broker: refused a connection from uid {}", cred.uid);
    }
}

/// Wait for `fd`; false if told to stop first.
fn wait(fd: &OwnedFd, signals: &OwnedFd, deadline: Option<Instant>) -> io::Result<bool> {
    let poll = |fd: &OwnedFd| libc::pollfd { fd: fd.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    let mut fds = [poll(fd), poll(signals)];
    loop {
        let ms = match deadline {
            None => -1,
            // Rounded up, so that a short remainder does not spin.
            Some(d) => (d.saturating_duration_since(Instant::now()).as_millis() + 1).min(60_000) as i32,
        };
        match unsafe { libc::poll(fds.as_mut_ptr(), 2, ms) } {
            0 if deadline.is_some_and(|d| Instant::now() >= d) => {
                return Err(io::ErrorKind::TimedOut.into());
            }
            0 => {}
            n if n > 0 => return Ok(fds[1].revents == 0),
            _ => {
                let e = Error::last_os_error();
                if e.kind() != io::ErrorKind::Interrupted {
                    return Err(e);
                }
            }
        }
    }
}

/// Whether the router goes away in time.
fn leaves(control: &OwnedFd, seconds: i32) -> bool {
    let mut fd = libc::pollfd { fd: control.as_raw_fd(), events: libc::POLLIN, revents: 0 };
    unsafe { libc::poll(&mut fd, 1, seconds * 1000) > 0 }
}

/// Block SIGTERM and SIGINT in every thread and receive them here instead.
fn signals() -> io::Result<OwnedFd> {
    unsafe {
        let mut set: libc::sigset_t = mem::zeroed();
        libc::sigemptyset(&mut set);
        libc::sigaddset(&mut set, libc::SIGTERM);
        libc::sigaddset(&mut set, libc::SIGINT);
        libc::sigprocmask(libc::SIG_BLOCK, &set, ptr::null_mut());
        match libc::signalfd(-1, &set, libc::SFD_CLOEXEC) {
            fd if fd < 0 => Err(Error::last_os_error()),
            fd => Ok(OwnedFd::from_raw_fd(fd)),
        }
    }
}

/// Until the returned function is called, exit at once when told to stop: a
/// mount that waits for an unreachable cluster has nothing to clean up.
fn exit_on_signal(signals: &OwnedFd) -> io::Result<impl FnOnce()> {
    let signals = signals.try_clone()?;
    let (ours, theirs) = sock::pair()?;
    let thread = thread::spawn(move || {
        if !matches!(wait(&theirs, &signals, None), Ok(true)) {
            eprintln!("cephfs-broker: told to stop before CephFS was mounted");
            unsafe { libc::_exit(0) };
        }
    });
    Ok(move || {
        drop(ours);
        let _ = thread.join();
    })
}

/// Memory shared with the router. Sealed, so the router cannot shrink it and
/// make our accesses fault.
fn shared(len: usize) -> io::Result<(OwnedFd, *mut u8)> {
    let name = CString::new("cephfs-broker").unwrap();
    unsafe {
        let fd = libc::memfd_create(name.as_ptr(), libc::MFD_CLOEXEC | libc::MFD_ALLOW_SEALING);
        if fd < 0 {
            return Err(Error::last_os_error());
        }
        let fd = OwnedFd::from_raw_fd(fd);
        let seals = libc::F_SEAL_SHRINK | libc::F_SEAL_GROW | libc::F_SEAL_SEAL;
        if libc::ftruncate(fd.as_raw_fd(), len as libc::off_t) < 0
            || libc::fcntl(fd.as_raw_fd(), libc::F_ADD_SEALS, seals) < 0
        {
            return Err(Error::last_os_error());
        }
        let prot = libc::PROT_READ | libc::PROT_WRITE;
        let map = libc::mmap(ptr::null_mut(), len, prot, libc::MAP_SHARED, fd.as_raw_fd(), 0);
        if map == libc::MAP_FAILED {
            return Err(Error::last_os_error());
        }
        Ok((fd, map.cast()))
    }
}

/// The router has gone, as it does when the VM stops.
fn left(e: &Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::EPIPE | libc::ECONNRESET))
}

fn lane(broker: &serve::Broker, sock: &OwnedFd, buf: serve::Buf) {
    let mut msg = vec![0; MAX_MSG];
    loop {
        match sock::recv::<Request>(sock, &mut msg, false) {
            Ok(Some((req, _))) => {
                if let Err(e) = sock::send(sock, &broker.handle(req, &buf), &[]) {
                    if !left(&e) {
                        outcome::failed(&format!("cannot reply: {e}"));
                    }
                    return;
                }
            }
            Ok(None) => return,
            Err(e) => {
                if !left(&e) {
                    outcome::failed(&format!("bad request: {e}"));
                }
                return;
            }
        }
    }
}

struct Lanes {
    socks: Vec<Arc<OwnedFd>>,
    threads: Vec<thread::JoinHandle<()>>,
}

/// Who gets the directory.
enum Server {
    Router(Lanes),
    Fuse(Arc<fuse::Session>),
}

/// Give the router its lanes, and serve them.
fn greet(control: &OwnedFd, opt: &Opt, broker: &Arc<serve::Broker>) -> Fallible<Lanes> {
    let io = |e: Error| e.to_string();
    let (mut ours, mut theirs, mut bufs) = (Vec::new(), Vec::new(), Vec::new());
    for _ in 0..opt.lanes {
        let (a, b) = sock::pair().map_err(io)?;
        let (memfd, buf) = shared(LANE_BUF).map_err(io)?;
        ours.push(Arc::new(a));
        bufs.push(buf);
        theirs.extend([b, memfd]);
    }
    let hello = Hello {
        version: VERSION,
        lanes: opt.lanes as u32,
        cache_timeout_ms: opt.cache_timeout_ms,
        direct_io: opt.direct_io,
        gid: opt.gid,
        groups: opt.groups.clone(),
    };
    let fds: Vec<_> = theirs.iter().map(AsRawFd::as_raw_fd).collect();
    sock::send(control, &hello, &fds).map_err(io)?;
    drop(theirs);

    let threads = ours
        .iter()
        .zip(bufs)
        .map(|(sock, buf)| {
            let (broker, sock, buf) = (broker.clone(), sock.clone(), serve::Buf(buf));
            thread::spawn(move || {
                lane(&broker, &sock, buf);
                // Others hold this socket too, so dropping it is not enough to
                // tell the router that the lane is gone.
                unsafe { libc::shutdown(sock.as_raw_fd(), libc::SHUT_RDWR) };
            })
        })
        .collect();
    Ok(Lanes { socks: ours, threads })
}

fn run(opt: Opt) -> Fallible<()> {
    if opt.uid == 0 || opt.gid == 0 || opt.groups.contains(&0) {
        return Err("refusing to serve files as root".into());
    }
    // To libcephfs, -1 means "whoever this process is".
    if opt.uid == u32::MAX || opt.gid == u32::MAX || opt.groups.contains(&u32::MAX) {
        return Err("invalid user or group ID".into());
    }
    if opt.run_as_uid == 0 || opt.run_as_gid == 0 || opt.run_as_uid == opt.uid {
        return Err("--run-as-uid must be neither root nor the job's user".into());
    }
    if opt.lanes == 0 || opt.lanes > MAX_LANES {
        return Err(format!("--lanes must be between 1 and {MAX_LANES}"));
    }
    if !opt.root.starts_with('/') || opt.root.split('/').any(|p| p == "..") {
        return Err("--root must be an absolute path without \"..\"".into());
    }

    // Privileged work first, while there is only one thread.
    let key = read_key(&opt.keyring, &opt.id)?;
    let listener = bind(&opt.placeholder)?;
    if opt.peer_uid != 0 {
        // A router without root's rights knows a placeholder by its owner.
        for path in [opt.placeholder.join(SOCKET_NAME), opt.placeholder.clone()] {
            std::os::unix::fs::lchown(&path, Some(opt.peer_uid), None)
                .map_err(|e| format!("cannot give away {}: {e}", path.display()))?;
        }
    }
    if let Some(path) = &opt.report {
        outcome::report_to(path).map_err(|e| format!("cannot open {}: {e}", path.display()))?;
    }
    let signals = signals().map_err(|e| format!("cannot set up signals: {e}"))?;
    confine::drop_privileges(opt.run_as_uid, opt.run_as_gid, &opt.conf)
        .map_err(|e| format!("cannot drop privileges: {e}"))?;

    let ceph = |what: &str| {
        let what = what.to_string();
        move |e: Error| format!("{what}: {e}")
    };
    let setup = ceph::Setup::new(&opt.id, Some(&opt.conf)).map_err(ceph("cannot set up Ceph client"))?;
    for option in &opt.ceph_options {
        let (k, v) = option.split_once('=').ok_or(format!("bad --ceph-option {option}"))?;
        setup.set(k, v).map_err(ceph(option))?;
    }
    // Set last: the job's isolation rests on the client checking permissions.
    for (k, v) in [
        ("key", key.as_str()),
        ("client_permissions", "true"),
        ("fuse_default_permissions", "false"),
        ("client_acl_type", "posix_acl"),
        ("admin_socket", ""),
        ("log_file", ""),
        ("log_to_stderr", "true"),
    ] {
        setup.set(k, v).map_err(ceph(k))?;
    }
    drop(key);
    let mounted = exit_on_signal(&signals).map_err(|e| format!("cannot watch for signals: {e}"))?;
    let mount = setup
        .mount(opt.fs.as_deref(), &opt.root, opt.uid, opt.gid, &opt.groups)
        .map_err(ceph("cannot mount CephFS"))?;
    let limits = serve::Limits { nodes: opt.max_nodes, open: opt.max_open_nodes, handles: opt.max_handles, dirs: opt.max_dirs };
    let mut groups = opt.groups.clone();
    groups.push(opt.gid);
    let mut root = mount.root().map_err(ceph("cannot open the root directory"))?;
    let mut above = Vec::new();
    if let Some(path) = &opt.path {
        (root, above) = serve::descend(root, path)?;
    }
    let flags = MountFlags { nosuid: opt.nosuid, nodev: opt.nodev, noexec: opt.noexec };
    let view = serve::View { read_only: opt.read_only, flags, show: opt.show };
    let broker = Arc::new(
        serve::Broker::new(mount, (root, above), view, opt.uid, groups, limits)
            .map_err(ceph("cannot open the root directory"))?,
    );
    mounted();

    let io = |e: Error| e.to_string();
    if unsafe { libc::listen(listener.as_raw_fd(), 1) } < 0 {
        return Err(io(Error::last_os_error()));
    }
    println!("READY");
    let _ = io::stdout().flush();
    notify("READY=1");

    let timeout = (opt.connect_timeout > 0).then(|| Duration::from_secs(opt.connect_timeout));
    let mut control = match accept(&listener, &signals, opt.peer_uid, timeout) {
        Ok(Some(control)) => control,
        Ok(None) => {
            // Never used.
            outcome::finished();
            return Ok(());
        }
        Err(e) if e.kind() == io::ErrorKind::TimedOut => {
            return Err(format!("no router connected within {} seconds", opt.connect_timeout));
        }
        Err(e) => return Err(io(e)),
    };
    // One router per broker.
    drop(listener);

    let server = if opt.fuse {
        let (ours, ended) = sock::pair().map_err(io)?;
        let (_, mut fds) = sock::recv::<u32>(&control, &mut vec![0; MAX_MSG], true)
            .map_err(io)?
            .ok_or("nobody handed over /dev/fuse")?;
        let (Some(fd), None) = (fds.pop(), fds.pop()) else { return Err("expected one file descriptor".into()) };
        let set = fuse::Settings {
            uid: opt.uid,
            valid: Duration::from_millis(opt.cache_timeout_ms.into()),
            direct_io: opt.direct_io,
            patience: Duration::from_secs(opt.interrupt_timeout),
        };
        let session = fuse::Session::start(fd, broker.clone(), set, opt.lanes, ended).map_err(io)?;
        // From here on, the end of the mount counts, and not that of the caller.
        control = ours;
        Server::Fuse(session)
    } else {
        Server::Router(greet(&control, &opt, &broker)?)
    };

    let (stop, stopped) = mpsc::channel::<()>();
    let checker = thread::spawn({
        let broker = broker.clone();
        let session = if let Server::Fuse(session) = &server { Some(session.clone()) } else { None };
        move || {
            while stopped.recv_timeout(Duration::from_secs(1)) == Err(mpsc::RecvTimeoutError::Timeout) {
                broker.check_closed_files();
                if let Some(session) = &session {
                    session.tick();
                }
            }
        }
    });

    // Nobody ever writes here, so any event means that the router or the mount
    // has gone.
    let gone = wait(&control, &signals, None).map_err(io)?;
    if !gone && opt.must_be_unused && !leaves(&control, LEAVE_TIMEOUT) {
        // The guest may have more to write, and we are about to stop it.
        outcome::failed("it was still in use");
    }
    // systemd is told not to kill us, so nothing else ends a stop that hangs.
    exit_after(opt.stop_timeout, "gave up on writing data back to Ceph", 1);
    match server {
        Server::Router(lanes) => {
            for sock in &lanes.socks {
                unsafe { libc::shutdown(sock.as_raw_fd(), libc::SHUT_RDWR) };
            }
            for t in lanes.threads {
                let _ = t.join();
            }
        }
        Server::Fuse(session) => {
            session.stop().map_err(io)?;
            session.join();
        }
    }
    drop(stop);
    let _ = checker.join();
    // Closes files and writes everything back. After that only goodbyes are
    // left, which libcephfs can wait for without end.
    let mount = broker.close_all();
    mount.check_all_closed(true);
    if let Err(e) = mount.sync().and_then(|()| broker.verify()) {
        outcome::failed(&format!("cannot write data back: {e}"));
    }
    outcome::finished();
    drop(broker);
    exit_after(UNMOUNT_TIMEOUT, "all data is written, but CephFS did not unmount", 0);
    drop(mount);
    Ok(())
}

fn exit_after(seconds: u64, why: &'static str, status: i32) {
    thread::spawn(move || {
        thread::sleep(Duration::from_secs(seconds));
        eprintln!("cephfs-broker: {why}");
        unsafe { libc::_exit(status) };
    });
}

/// Tell systemd, if it started us.
fn notify(message: &str) {
    if let (Some(path), Ok(sock)) = (std::env::var_os("NOTIFY_SOCKET"), UnixDatagram::unbound()) {
        let _ = sock.send_to(message.as_bytes(), Path::new(&path));
    }
}

fn main() {
    if let Err(e) = run(Opt::parse()) {
        notify(&format!("STATUS={}", e.replace('\n', " ")));
        eprintln!("cephfs-broker: {e}");
        process::exit(1);
    }
}

#[cfg(test)]
mod tests {
    use super::parse_key;

    #[test]
    fn finds_the_right_key() {
        let text = "[client.a]\n\tkey = AAA==\n[client.b]\n key=BBB==\n caps mds = \"allow\"\n";
        assert_eq!(parse_key(text, "a").as_deref(), Some("AAA=="));
        assert_eq!(parse_key(text, "b").as_deref(), Some("BBB=="));
        assert_eq!(parse_key(text, "c"), None);
    }
}
