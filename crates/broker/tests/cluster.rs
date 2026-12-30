//! Tests against a real cluster, prepared by dev/test. They play the part of a
//! router, honest or otherwise.

use cephfs_proto::client::{read_offset, Client};
use cephfs_proto::*;
use std::io::{BufRead, BufReader, Read};
use std::os::fd::AsRawFd;
use std::os::unix::fs::{FileExt, PermissionsExt};
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};

const ALICE: u32 = 1001;
const BOB: u32 = 1002;
const PROJECT: &str = "2000";
const RUN_AS: &str = "990";

struct Broker {
    child: Child,
    dir: PathBuf,
}

impl Broker {
    fn start(uid: u32, extra: &[&str]) -> Broker {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = PathBuf::from(format!("/tmp/broker-test-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
        let id = uid.to_string();
        let mut child = Command::new(env!("CARGO_BIN_EXE_cephfs-broker"))
            .args(["--uid", &id, "--gid", &id, "--id", "admin", "--fs", "cephfs"])
            .args(["--keyring", "/etc/ceph/ceph.client.admin.keyring"])
            .args(["--run-as-uid", RUN_AS, "--run-as-gid", RUN_AS])
            .arg("--placeholder")
            .arg(&dir)
            .args(if extra.contains(&"--root") { &[][..] } else { &["--root", "/shared"][..] })
            .args(extra)
            .stdout(Stdio::piped())
            .spawn()
            .unwrap();
        let mut line = String::new();
        BufReader::new(child.stdout.as_mut().unwrap()).read_line(&mut line).unwrap();
        assert_eq!(line, "READY\n");
        Broker { child, dir }
    }

    fn socket(&self) -> PathBuf {
        self.dir.join(SOCKET_NAME)
    }

    fn connect(&self) -> Client {
        use std::os::unix::ffi::OsStrExt;
        Client::new(sock::connect(self.socket().as_os_str().as_bytes()).unwrap()).unwrap()
    }

    fn wait(&mut self) -> bool {
        let start = Instant::now();
        while start.elapsed() < Duration::from_secs(20) {
            if let Some(status) = self.child.try_wait().unwrap() {
                return status.success();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("broker did not exit");
    }
}

impl Drop for Broker {
    fn drop(&mut self) {
        // Not SIGKILL: that leaves a session whose capabilities stall every
        // other client until the MDS times it out.
        unsafe { libc::kill(self.child.id() as i32, libc::SIGTERM) };
        let _ = self.child.wait();
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

fn errno<T: std::fmt::Debug>(r: std::io::Result<T>) -> i32 {
    r.expect_err("should have failed").raw_os_error().unwrap()
}

/// Shorthand for the requests tests make most.
trait Ops {
    fn look(&self, parent: u64, name: &str) -> std::io::Result<(u64, Attr)>;
    fn walk(&self, path: &str) -> u64;
    fn put(&self, parent: u64, name: &str, data: &[u8]) -> u64;
    fn open(&self, node: u64, flags: i32) -> std::io::Result<u64>;
    fn get(&self, fh: u64, off: u64, len: u32) -> Vec<u8>;
    fn dir(&self, parent: u64, name: &str) -> u64;
}

impl Ops for Client {
    fn look(&self, parent: u64, name: &str) -> std::io::Result<(u64, Attr)> {
        match self.call(&Request::Lookup { parent, name: name.into() })? {
            Reply::Entry { node, attr } => Ok((node, attr)),
            r => panic!("{r:?}"),
        }
    }
    fn walk(&self, path: &str) -> u64 {
        path.split('/').fold(ROOT_NODE, |node, name| self.look(node, name).unwrap().0)
    }
    fn put(&self, parent: u64, name: &str, data: &[u8]) -> u64 {
        let flags = libc::O_RDWR as u32;
        let req = Request::Create { parent, name: name.into(), mode: 0o644, flags };
        let Reply::Created { node, fh, .. } = self.call(&req).unwrap() else { panic!() };
        for (i, chunk) in data.chunks(LANE_BUF).enumerate() {
            let mut lane = self.hold();
            lane.shared().write_all_at(chunk, 0).unwrap();
            let req = Request::Write { fh, off: (i * LANE_BUF) as u64, len: chunk.len() as u32 };
            assert_eq!(lane.call(&req).unwrap(), Reply::Count(chunk.len() as u64));
        }
        self.call(&Request::Release { fh }).unwrap();
        node
    }
    fn open(&self, node: u64, flags: i32) -> std::io::Result<u64> {
        match self.call(&Request::Open { node, flags: flags as u32 })? {
            Reply::Handle(h) => Ok(h),
            r => panic!("{r:?}"),
        }
    }
    fn get(&self, fh: u64, off: u64, len: u32) -> Vec<u8> {
        let mut lane = self.hold();
        let Reply::Count(n) = lane.call(&Request::Read { fh, off, len }).unwrap() else { panic!() };
        let mut out = vec![0; n as usize];
        lane.shared().read_exact_at(&mut out, read_offset(n as usize)).unwrap();
        out
    }
    fn dir(&self, parent: u64, name: &str) -> u64 {
        match self.call(&Request::Mkdir { parent, name: name.into(), mode: 0o755 }).unwrap() {
            Reply::Entry { node, .. } => node,
            r => panic!("{r:?}"),
        }
    }
}

#[test]
#[ignore = "needs a cluster"]
fn acts_only_as_the_job_user() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let bob = c.walk("bob");
    assert_eq!(errno(c.look(bob, "secret")), libc::EACCES);
    assert_eq!(errno(c.call(&Request::Opendir { node: bob })), libc::EACCES);

    let private = c.walk("bob-open/private");
    assert_eq!(errno(c.open(private, libc::O_RDONLY)), libc::EACCES);
    let public = c.walk("bob-open/public");
    let fh = c.open(public, libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"bob's public");
    assert_eq!(errno(c.open(public, libc::O_RDWR)), libc::EACCES);
    assert_eq!(errno(c.open(public, libc::O_RDONLY | libc::O_TRUNC)), libc::EACCES);

    // A read-only handle must not write.
    let mut lane = c.hold();
    assert_eq!(errno(lane.call(&Request::Write { fh, off: 0, len: 4 })), libc::EBADF);
    drop(lane);
    assert_eq!(c.get(fh, 0, 100), b"bob's public");

    let set = |valid, set: SetAttr| SetAttr { valid, ..set };
    for s in [
        set(SET_MODE, SetAttr { mode: 0o777, ..Default::default() }),
        set(SET_UID, SetAttr { uid: ALICE, ..Default::default() }),
        set(SET_SIZE, SetAttr::default()),
        set(SET_MTIME, SetAttr::default()),
    ] {
        let e = errno(c.call(&Request::Setattr { node: public, set: s }));
        assert!(e == libc::EPERM || e == libc::EACCES, "{s:?}: {e}");
    }
    let parent = c.walk("bob-open");
    assert_eq!(errno(c.call(&Request::Unlink { parent, name: b"public".to_vec() })), libc::EACCES);
    let mkdir = Request::Mkdir { parent, name: b"x".to_vec(), mode: 0o777 };
    assert_eq!(errno(c.call(&mkdir)), libc::EACCES);

    // New files belong to the job, and cannot be given away.
    let home = c.walk("alice");
    let mine = c.put(home, "mine", b"x");
    let (_, attr) = c.look(home, "mine").unwrap();
    assert_eq!((attr.uid, attr.gid), (ALICE, ALICE));
    let give = SetAttr { valid: SET_UID, uid: BOB, ..Default::default() };
    assert_eq!(errno(c.call(&Request::Setattr { node: mine, set: give })), libc::EPERM);
}

#[test]
#[ignore = "needs a cluster"]
fn groups_come_from_the_command_line() {
    let without = Broker::start(ALICE, &[]);
    let c = without.connect();
    let project = c.walk("project");
    assert_eq!(errno(c.call(&Request::Opendir { node: project })), libc::EACCES);

    // Several groups, so that a bad list is unlikely to pass by luck.
    let with = Broker::start(ALICE, &["--groups", &format!("3001,3002,{PROJECT},3003")]);
    let c = with.connect();
    let project = c.walk("project");
    c.put(project, "shared-file", b"hi");
    // The directory is setgid.
    assert_eq!(c.look(project, "shared-file").unwrap().1.gid, 2000);
}

#[test]
#[ignore = "needs a cluster"]
fn cannot_leave_the_root() {
    let b = Broker::start(ALICE, &["--root", "/shared/alice"]);
    let c = b.connect();
    for name in ["..", ".", "", "../bob", "/outside", "a/b"] {
        assert_eq!(errno(c.look(ROOT_NODE, name)), libc::EINVAL, "{name:?}");
    }
    assert_eq!(errno(c.look(ROOT_NODE, "nul\0byte")), libc::EINVAL);
    assert_eq!(errno(c.look(ROOT_NODE, &"x".repeat(256))), libc::ENAMETOOLONG);
    let up = Request::Rename {
        parent: ROOT_NODE,
        name: b"..".to_vec(),
        newparent: ROOT_NODE,
        newname: b"x".to_vec(),
    };
    assert_eq!(errno(c.call(&up)), libc::EINVAL);

    // Symlinks are data; the guest resolves them in its own namespace.
    let link = Request::Symlink { parent: ROOT_NODE, name: b"esc".to_vec(), target: b"../../outside".to_vec() };
    let Reply::Entry { node, attr } = c.call(&link).unwrap() else { panic!() };
    assert_eq!(attr.mode & libc::S_IFMT, libc::S_IFLNK);
    assert_eq!(c.call(&Request::Readlink { node }).unwrap(), Reply::Bytes(b"../../outside".to_vec()));
    assert!(c.look(node, "file").is_err());
    assert!(c.open(node, libc::O_RDONLY).is_err());
}

#[test]
#[ignore = "needs a cluster"]
fn forged_ids_are_refused() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    for node in [0, 2, 999, u64::MAX] {
        assert_eq!(errno(c.call(&Request::Getattr { node })), libc::ESTALE);
        assert_eq!(errno(c.call(&Request::Release { fh: node }).and(c.call(&Request::Readdir { fh: node, off: 0, max: 4096 }))), libc::EBADF);
        assert_eq!(errno(c.call(&Request::Read { fh: node, off: 0, len: 1 })), libc::EBADF);
    }
    // Handles of the wrong kind.
    let Reply::Handle(dir) = c.call(&Request::Opendir { node: ROOT_NODE }).unwrap() else { panic!() };
    assert_eq!(errno(c.call(&Request::Read { fh: dir, off: 0, len: 1 })), libc::EBADF);
    // Out-of-range sizes and offsets.
    let home = c.walk("alice");
    let f = c.put(home, "range", b"abc");
    let fh = c.open(f, libc::O_RDWR).unwrap();
    assert_eq!(errno(c.call(&Request::Read { fh, off: 0, len: LANE_BUF as u32 + 1 })), libc::EINVAL);
    assert_eq!(errno(c.call(&Request::Write { fh, off: 0, len: u32::MAX })), libc::EINVAL);
    assert_eq!(errno(c.call(&Request::Read { fh, off: u64::MAX, len: 1 })), libc::EINVAL);
    let device = Request::Mknod { parent: home, name: b"dev".to_vec(), mode: libc::S_IFBLK | 0o666 };
    assert_eq!(errno(c.call(&device)), libc::EPERM);
}

#[test]
#[ignore = "needs a cluster"]
fn malformed_messages_cost_only_their_lane() {
    use std::os::unix::ffi::OsStrExt;
    let b = Broker::start(ALICE, &[]);
    let control = sock::connect(b.socket().as_os_str().as_bytes()).unwrap();
    let mut buf = vec![0; MAX_MSG];
    let (hello, fds) = sock::recv::<Hello>(&control, &mut buf, true).unwrap().unwrap();
    assert_eq!(fds.len(), 2 * hello.lanes as usize);

    // The router must not be able to make the broker fault.
    assert_eq!(unsafe { libc::ftruncate(fds[1].as_raw_fd(), 0) }, -1);
    assert_eq!(std::io::Error::last_os_error().raw_os_error(), Some(libc::EPERM));

    for (lane, junk) in [&[0xff_u8; 64][..], &[1], &[0, 0]].iter().enumerate() {
        let fd = fds[2 * lane].as_raw_fd();
        assert!(unsafe { libc::send(fd, junk.as_ptr().cast(), junk.len(), 0) } > 0);
        assert!(sock::recv::<Reply>(&fds[2 * lane], &mut buf, false).unwrap().is_none());
    }
    sock::send(&fds[6], &Request::Getattr { node: ROOT_NODE }, &[]).unwrap();
    let (reply, _) = sock::recv::<Reply>(&fds[6], &mut buf, false).unwrap().unwrap();
    assert!(matches!(reply, Reply::Attr(_)));
}

#[test]
#[ignore = "needs a cluster"]
fn data_survives_and_other_clients_see_it() {
    let data: Vec<u8> = (0..3 * LANE_BUF + 12345).map(|i| (i * 7 + i / 251) as u8).collect();
    let mut first = Broker::start(ALICE, &[]);
    let second = Broker::start(ALICE, &[]);
    let (a, b) = (first.connect(), second.connect());
    let home = a.walk("alice");
    a.put(home, "data", &data);

    // Nothing was synced: Ceph has to recall the writer's buffers.
    let check = |c: &Client| {
        let fh = c.open(c.walk("alice/data"), libc::O_RDONLY).unwrap();
        let mut got = Vec::new();
        loop {
            let part = c.get(fh, got.len() as u64, LANE_BUF as u32);
            if part.is_empty() {
                break;
            }
            got.extend(part);
        }
        assert!(got == data);
    };
    check(&b);

    // Written, not synced, and then the router vanishes.
    a.put(home, "late", b"unsynced");
    drop(a);
    assert!(first.wait());
    let fh = b.open(b.walk("alice/late"), libc::O_RDONLY).unwrap();
    assert_eq!(b.get(fh, 0, 100), b"unsynced");
}

#[test]
#[ignore = "needs a cluster"]
fn stops_cleanly_on_sigterm() {
    let mut b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let home = c.walk("alice");
    c.put(home, "before-term", b"kept");
    unsafe { libc::kill(b.child.id() as i32, libc::SIGTERM) };
    assert!(b.wait());
    assert_eq!(errno(c.call(&Request::Syncfs)), libc::ENOTCONN);
    assert_eq!(errno(c.call(&Request::Syncfs)), libc::ENOTCONN);

    let again = Broker::start(ALICE, &[]);
    let c = again.connect();
    let fh = c.open(c.walk("alice/before-term"), libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"kept");
}

#[test]
#[ignore = "needs a cluster"]
fn lists_large_directories_from_any_offset() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let dir = c.dir(c.walk("alice"), "many");
    let mut want: Vec<String> = (0..1500).map(|i| format!("file-{i:05}-{}", "x".repeat(i % 60))).collect();
    for name in &want {
        c.call(&Request::Mknod { parent: dir, name: name.clone().into(), mode: libc::S_IFREG | 0o644 }).unwrap();
    }
    want.extend([".".into(), "..".into()]);
    want.sort();
    let Reply::Handle(fh) = c.call(&Request::Opendir { node: dir }).unwrap() else { panic!() };
    let list = |mut off: u64| {
        let mut out = Vec::new();
        loop {
            let Reply::Dirents(part) = c.call(&Request::Readdir { fh, off, max: 4096 }).unwrap() else { panic!() };
            assert!(part.iter().map(|d| dirent_size(d.name.len())).sum::<u32>() <= 4096);
            let Some(last) = part.last() else { return out };
            assert_ne!(last.off, 0);
            off = last.off;
            out.extend(part);
        }
    };
    let names = |l: &[Dirent]| l.iter().map(|d| String::from_utf8(d.name.clone()).unwrap()).collect::<Vec<_>>();
    let all = list(0);
    let mut got = names(&all);
    got.sort();
    assert_eq!(got, want);
    // Going back to an earlier entry continues from just after it.
    assert_eq!(names(&list(all[700].off)), names(&all)[701..]);
    assert_eq!(names(&list(0)), names(&all));
}

#[test]
#[ignore = "needs a cluster"]
fn nodes_follow_inodes_and_lookups() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let dir = c.dir(c.walk("alice"), "nodes");
    let a = c.put(dir, "a", b"linked");
    let link = Request::Link { node: a, newparent: dir, newname: b"b".to_vec() };
    let Reply::Entry { node, attr } = c.call(&link).unwrap() else { panic!() };
    assert_eq!((node, attr.nlink), (a, 2));

    // Three lookups so far: create, link, and this one.
    assert_eq!(c.look(dir, "a").unwrap().0, a);
    c.call(&Request::Forget { nodes: vec![(a, 2)] }).unwrap();
    c.call(&Request::Getattr { node: a }).unwrap();
    c.call(&Request::Forget { nodes: vec![(a, 1)] }).unwrap();
    assert_eq!(errno(c.call(&Request::Getattr { node: a })), libc::ESTALE);
    c.call(&Request::Forget { nodes: vec![(ROOT_NODE, 1000)] }).unwrap();
    c.call(&Request::Getattr { node: ROOT_NODE }).unwrap();

    // An open file outlives its name and its node.
    let a = c.look(dir, "a").unwrap().0;
    let fh = c.open(a, libc::O_RDONLY).unwrap();
    for name in ["a", "b"] {
        c.call(&Request::Unlink { parent: dir, name: name.into() }).unwrap();
    }
    c.call(&Request::Forget { nodes: vec![(a, 1)] }).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"linked");

    c.call(&Request::Reset).unwrap();
    assert_eq!(errno(c.call(&Request::Read { fh, off: 0, len: 1 })), libc::EBADF);
    assert_eq!(errno(c.call(&Request::Getattr { node: dir })), libc::ESTALE);
    c.walk("alice/nodes");
}

#[test]
#[ignore = "needs a cluster"]
fn read_only_refuses_changes() {
    let b = Broker::start(BOB, &["--read-only"]);
    let c = b.connect();
    let dir = c.walk("bob");
    let file = c.walk("bob/secret");
    let fh = c.open(file, libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"bob's secret");
    let set = SetAttr { valid: SET_SIZE, ..Default::default() };
    for req in [
        Request::Setattr { node: file, set },
        Request::Open { node: file, flags: libc::O_RDWR as u32 },
        Request::Open { node: file, flags: (libc::O_RDONLY | libc::O_TRUNC) as u32 },
        Request::Unlink { parent: dir, name: b"secret".to_vec() },
        Request::Create { parent: dir, name: b"n".to_vec(), mode: 0o600, flags: 0 },
        Request::Write { fh, off: 0, len: 1 },
        Request::Setxattr { node: file, name: b"user.x".to_vec(), value: vec![], flags: 0 },
    ] {
        assert_eq!(errno(c.call(&req)), libc::EROFS, "{req:?}");
    }
}

#[test]
#[ignore = "needs a cluster"]
fn xattrs_are_limited_to_user_names() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let node = c.put(c.walk("alice"), "attrs", b"");
    let set = |name: &str, value: &[u8]| {
        c.call(&Request::Setxattr { node, name: name.into(), value: value.into(), flags: 0 })
    };
    let get = |name: &str, size| c.call(&Request::Getxattr { node, name: name.into(), size });
    set("user.colour", b"blue").unwrap();
    assert_eq!(get("user.colour", 0).unwrap(), Reply::Count(4));
    assert_eq!(get("user.colour", 100).unwrap(), Reply::Bytes(b"blue".to_vec()));
    assert_eq!(errno(get("user.colour", 2)), libc::ERANGE);
    assert_eq!(errno(get("user.missing", 100)), libc::ENODATA);
    let list = Request::Listxattr { node, size: 4096 };
    assert_eq!(c.call(&list).unwrap(), Reply::Bytes(b"user.colour\0".to_vec()));
    for name in ["trusted.x", "security.capability", "ceph.quota.max_bytes", "system.posix_acl_access"] {
        assert_eq!(errno(set(name, b"1")), libc::EOPNOTSUPP, "{name}");
    }
    c.call(&Request::Removexattr { node, name: b"user.colour".to_vec() }).unwrap();
    assert_eq!(errno(get("user.colour", 0)), libc::ENODATA);
}

#[test]
#[ignore = "needs a cluster"]
fn process_is_confined() {
    let b = Broker::start(ALICE, &[]);
    let proc = PathBuf::from(format!("/proc/{}", b.child.id()));
    let status = std::fs::read_to_string(proc.join("status")).unwrap();
    let field = |name: &str| {
        let line = status.lines().find(|l| l.starts_with(name)).unwrap();
        line.split_whitespace().skip(1).collect::<Vec<_>>().join(" ")
    };
    assert_eq!(field("Uid:"), "990 990 990 990");
    assert_eq!(field("Gid:"), "990 990 990 990");
    assert_eq!(field("Groups:"), "");
    for caps in ["CapPrm:", "CapEff:", "CapInh:", "CapAmb:"] {
        assert_eq!(u64::from_str_radix(&field(caps), 16).unwrap(), 0, "{caps}");
    }
    assert_eq!(field("NoNewPrivs:"), "1");
    assert_eq!(field("Seccomp:"), "2");
    // Every thread, including those libcephfs started.
    for task in std::fs::read_dir(proc.join("task")).unwrap() {
        let s = std::fs::read_to_string(task.unwrap().path().join("status")).unwrap();
        assert!(s.contains("Uid:\t990\t990\t990\t990") && s.contains("NoNewPrivs:\t1") && s.contains("Seccomp:\t2"));
    }
    // Not dumpable: other processes of the same user cannot read its memory.
    let out = Command::new("setpriv")
        .args(["--reuid", RUN_AS, "--regid", RUN_AS, "--clear-groups", "cat"])
        .arg(proc.join("environ"))
        .output()
        .unwrap();
    assert!(!out.status.success());
    // The router, as another user, cannot connect.
    let mut only_990 = Broker::start(ALICE, &["--peer-uid", "990"]);
    let path = only_990.socket();
    use std::os::unix::ffi::OsStrExt;
    assert!(Client::new(sock::connect(path.as_os_str().as_bytes()).unwrap()).is_err());
    assert!(only_990.child.try_wait().unwrap().is_none());
}

#[test]
#[ignore = "needs a cluster"]
fn refuses_unsafe_options() {
    let fails = |args: &[&str]| {
        let mut child = Command::new(env!("CARGO_BIN_EXE_cephfs-broker"))
            .args(["--placeholder", "/nonexistent", "--id", "admin", "--keyring", "/etc/ceph/ceph.client.admin.keyring"])
            .args(args)
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        assert!(!child.wait().unwrap().success());
        let mut text = String::new();
        child.stderr.take().unwrap().read_to_string(&mut text).unwrap();
        text
    };
    let ids = |uid, run| ["--uid", uid, "--gid", "5", "--run-as-uid", run, "--run-as-gid", "990", "--root"];
    assert!(fails(&[&ids("0", "990")[..], &["/x"]].concat()).contains("as root"));
    assert!(fails(&[&ids("4294967295", "990")[..], &["/x"]].concat()).contains("invalid"));
    assert!(fails(&[&ids("5", "0")[..], &["/x"]].concat()).contains("--run-as-uid"));
    assert!(fails(&[&ids("5", "5")[..], &["/x"]].concat()).contains("--run-as-uid"));
    assert!(fails(&[&ids("5", "990")[..], &["/x/../y"]].concat()).contains("--root"));
}

/// Cost of the protocol itself: everything here is served from the client cache.
/// Run with: cargo test --release --test cluster -- --ignored --nocapture measure
#[test]
#[ignore = "needs a cluster"]
fn measure_round_trips() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let node = c.put(c.walk("alice"), "bench", &vec![7; 64 << 20]);
    let fh = c.open(node, libc::O_RDONLY).unwrap();
    let each = |n: u32, what: &str, f: &dyn Fn(u32)| {
        let start = Instant::now();
        (0..n).for_each(f);
        println!("{what}: {:.1} us each", start.elapsed().as_secs_f64() * 1e6 / n as f64);
    };
    let read = |off: u64, len: u32| c.call(&Request::Read { fh, off, len }).unwrap();
    each(20_000, "getattr", &|_| drop(c.call(&Request::Getattr { node }).unwrap()));
    for _ in 0..2 {
        each(64, "read 1 MiB", &|i| drop(read((i as u64) << 20, 1 << 20)));
    }
    each(20_000, "read 4 KiB", &|i| drop(read((i as u64 % 4096) << 12, 4096)));
}

#[test]
#[ignore = "needs a cluster"]
fn gives_up_when_no_router_comes() {
    let mut broker = Broker::start(ALICE, &["--connect-timeout", "1"]);
    let start = Instant::now();
    assert!(!broker.wait(), "should report failure");
    let took = start.elapsed();
    assert!(took > Duration::from_millis(500) && took < Duration::from_secs(10), "{took:?}");

    // Once connected, the timeout no longer applies.
    let mut broker = Broker::start(ALICE, &["--connect-timeout", "1"]);
    let client = broker.connect();
    std::thread::sleep(Duration::from_millis(1500));
    assert!(broker.child.try_wait().unwrap().is_none());
    drop(client);
    assert!(broker.wait());
}
