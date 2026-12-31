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
            .args(["--uid", &id, "--gid", &id, "--fs", "cephfs"])
            .args(if extra.contains(&"--id") { &[][..] } else { &["--id", "admin"][..] })
            .args(if extra.contains(&"--keyring") { &[][..] } else { &["--keyring", "/etc/ceph/ceph.client.admin.keyring"][..] })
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
            let req = Request::Write { fh, off: (i * LANE_BUF) as u64, len: chunk.len() as u32, append: false, delayed: false };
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
    assert_eq!(errno(lane.call(&Request::Write { fh, off: 0, len: 4, append: false, delayed: false })), libc::EBADF);
    drop(lane);
    assert_eq!(c.get(fh, 0, 100), b"bob's public");

    let set = |valid, set: SetAttr| SetAttr { valid, ..set };
    for s in [
        set(SET_MODE, SetAttr { mode: 0o777, ..Default::default() }),
        set(SET_UID, SetAttr { uid: ALICE, ..Default::default() }),
        set(SET_SIZE, SetAttr::default()),
        set(SET_MTIME, SetAttr::default()),
    ] {
        let e = errno(c.call(&Request::Setattr { node: public, set: s, fh: None }));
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
    assert_eq!(errno(c.call(&Request::Setattr { node: mine, set: give, fh: None })), libc::EPERM);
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
fn serves_a_directory_below_the_root() {
    let whole = Broker::start(BOB, &[]);
    let w = whole.connect();
    let top = w.dir(w.walk("bob-open"), "sub");
    w.put(w.dir(top, "deep"), "file", b"deep down");
    let link = |name: &str, target: &str| {
        w.call(&Request::Symlink { parent: top, name: name.into(), target: target.into() }).unwrap();
    };
    link("up", "../private");

    let b = Broker::start(BOB, &["--path", "bob-open/sub"]);
    let c = b.connect();
    let fh = c.open(c.walk("deep/file"), libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"deep down");
    for name in ["..", ".", "../private", "/shared"] {
        assert_eq!(errno(c.look(ROOT_NODE, name)), libc::EINVAL, "{name:?}");
    }
    assert_eq!(errno(c.look(ROOT_NODE, "private")), libc::ENOENT);
    let (up, _) = c.look(ROOT_NODE, "up").unwrap();
    assert!(c.look(up, "x").is_err() && c.open(up, libc::O_RDONLY).is_err());
    // It stays the same directory when another client moves it.
    let (parent, name) = (w.walk("bob-open"), b"sub".to_vec());
    w.call(&Request::Rename { parent, name, newparent: parent, newname: b"sub2".to_vec() }).unwrap();
    w.dir(w.walk("bob-open"), "sub");
    c.call(&Request::Reset).unwrap();
    c.walk("deep/file");
}

#[test]
#[ignore = "needs a cluster"]
fn show_hides_the_rest() {
    let names = |c: &Client, max| {
        let Reply::Handle(fh) = c.call(&Request::Opendir { node: ROOT_NODE }).unwrap() else { panic!() };
        let (mut names, mut off) = (Vec::new(), 0);
        loop {
            let Reply::Dirents(part) = c.call(&Request::Readdir { fh, off, max }).unwrap() else { panic!() };
            let Some(last) = part.last() else { break };
            off = last.off;
            names.extend(part.into_iter().map(|e| String::from_utf8(e.name).unwrap()));
        }
        names.retain(|n| n != "." && n != "..");
        names.sort();
        names
    };
    let start = |show: &'static str| {
        Broker::start(ALICE, &["--root", "/projects", "--groups", PROJECT, "--show", show])
    };
    for (show, want) in [
        ("user", &["hers"][..]),
        ("group", &["ours"]),
        ("user+group", &["hers", "ours"]),
        ("user+group+world", &["hers", "link", "note", "open", "ours"]),
    ] {
        let b = start(show);
        let c = b.connect();
        // Small pages: some have nothing to show, which must not end the listing.
        assert_eq!(names(&c, 1024), want, "{show}");
        assert_eq!(names(&c, 65536), want, "{show}");
        for name in ["hers", "ours", "open", "theirs", "pass", "shut", "note", "link", "closed-000", ".snap", "no-such"] {
            let found = c.look(ROOT_NODE, name);
            if want.contains(&name) {
                found.unwrap();
            } else {
                assert_eq!(errno(found), libc::ENOENT, "{show}: {name}");
            }
        }
    }

    // Alice may write in /projects, but nothing there can be changed or probed.
    let b = start("user+group");
    let c = b.connect();
    let (hers, _) = c.look(ROOT_NODE, "hers").unwrap();
    c.walk("ours/file");
    let made = c.put(hers, "made", b"x");
    c.call(&Request::Mkdir { parent: hers, name: b"dir".to_vec(), mode: 0o755 }).unwrap();
    for name in ["note", "theirs", "hers", "no-such"] {
        let (parent, name) = (ROOT_NODE, name.as_bytes().to_vec());
        let other = b"other".to_vec();
        for req in [
            Request::Create { parent, name: name.clone(), mode: 0o644, flags: libc::O_RDWR as u32 },
            Request::Mkdir { parent, name: name.clone(), mode: 0o755 },
            Request::Mknod { parent, name: name.clone(), mode: libc::S_IFREG | 0o644 },
            Request::Symlink { parent, name: name.clone(), target: b"x".to_vec() },
            Request::Unlink { parent, name: name.clone() },
            Request::Rmdir { parent, name: name.clone() },
            Request::Rename { parent, name: name.clone(), newparent: hers, newname: other.clone() },
            Request::Rename { parent: hers, name: b"made".to_vec(), newparent: parent, newname: name.clone() },
            Request::Link { node: made, newparent: parent, newname: name.clone() },
        ] {
            assert_eq!(errno(c.call(&req)), libc::EACCES, "{req:?}");
        }
    }
    // Below the top everything is as usual, snapshots too.
    c.look(hers, ".snap").unwrap();
    assert!(c.look(c.walk("ours"), "..").is_err());
}

/// The key could open any path. Whether the job's user could is what counts.
#[test]
#[ignore = "needs a cluster"]
fn path_is_walked_as_the_job_user() {
    let b = Broker::start(ALICE, &["--path", "alice"]);
    b.connect().put(ROOT_NODE, "in-path", b"x");
    let member = ["--groups", PROJECT, "--path", "project"];
    Broker::start(ALICE, &member).connect().look(ROOT_NODE, "tool").unwrap();

    let id = ALICE.to_string();
    let fails = |path: &str| {
        let dir = std::env::temp_dir().join(format!("broker-path-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
        let out = Command::new(env!("CARGO_BIN_EXE_cephfs-broker"))
            .args(["--uid", &id, "--gid", &id, "--id", "admin", "--fs", "cephfs", "--root", "/shared"])
            .args(["--keyring", "/etc/ceph/ceph.client.admin.keyring", "--connect-timeout", "5"])
            .args(["--run-as-uid", RUN_AS, "--run-as-gid", RUN_AS, "--path", path, "--placeholder"])
            .arg(&dir)
            .output()
            .unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(!out.status.success(), "{path:?}");
        assert!(!String::from_utf8_lossy(&out.stdout).contains("READY"), "{path:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    for (path, want) in [
        ("bob/inside", "\"inside\": Permission denied"),
        ("link", "\"link\": symbolic links are not followed"),
        ("bob-open/public", "\"public\": Not a directory"),
        ("missing", "\"missing\": No such file"),
        ("../outside", "\"..\": Invalid argument"),
        ("alice/../bob-open", "\"..\": Invalid argument"),
        ("/outside", "\"\": Invalid argument"),
        ("", "\"\": Invalid argument"),
    ] {
        let text = fails(path);
        assert!(text.contains(want), "{path:?}: {text}");
    }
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
    assert_eq!(errno(c.call(&Request::Write { fh, off: 0, len: u32::MAX, append: false, delayed: false })), libc::EINVAL);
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

    // Closing a deleted file is no reason for an error.
    let a = c.put(dir, "gone", b"");
    let written = c.open(a, libc::O_RDWR).unwrap();
    c.call(&Request::Unlink { parent: dir, name: b"gone".to_vec() }).unwrap();
    for req in [
        Request::Write { fh: written, off: 0, len: 5000, append: false, delayed: false },
        Request::Flush { fh: written },
        Request::Fsync { fh: written, datasync: false },
        Request::Flush { fh: written },
    ] {
        c.call(&req).unwrap();
    }

    c.call(&Request::Reset).unwrap();
    assert_eq!(errno(c.call(&Request::Read { fh, off: 0, len: 1 })), libc::EBADF);
    assert_eq!(errno(c.call(&Request::Getattr { node: dir })), libc::ESTALE);
    c.walk("alice/nodes");
}

/// How long libcephfs may take to trim its cache.
const TRIM_TIME: Duration = Duration::from_secs(3);

/// Keep few inodes open, and have libcephfs itself remember next to nothing.
const FORGETFUL: [&str; 4] = ["--max-open-nodes", "4", "--ceph-option", "client_cache_size=1"];

/// The broker keeps few inodes open and has to find the others again.
#[test]
#[ignore = "needs a cluster"]
fn closed_nodes_are_opened_again() {
    // Also with a key that is good for one directory only.
    let caps = ["mon", "allow r", "osd", "allow rw", "mds", "allow rw path=/shared/alice"];
    let keyring = "/tmp/alice.keyring";
    let made = Command::new("ceph").args(["auth", "get-or-create", "client.alice"]).args(caps).args(["-o", keyring]).output();
    assert!(made.unwrap().status.success());
    for (name, extra) in [
        ("whole", &["--path", "alice"][..]),
        ("limited", &["--root", "/shared/alice", "--id", "alice", "--keyring", keyring][..]),
    ] {
        let file = |i: usize| format!("content {i}").into_bytes();
        // Another client makes them: libcephfs keeps what is new.
        let maker = Broker::start(ALICE, extra);
        let m = maker.connect();
        let top = m.dir(ROOT_NODE, name);
        let dirs: Vec<_> = (0..12).map(|i| m.dir(top, &format!("d{i}"))).collect();
        for i in 0..60 {
            m.put(dirs[i % 12], &format!("f{i}"), &file(i));
        }
        drop((m, maker));
        let b = Broker::start(ALICE, &[extra, &FORGETFUL].concat());
        let c = b.connect();
        let top = c.walk(name);
        let dirs: Vec<_> = (0..12).map(|i| c.look(top, &format!("d{i}")).unwrap().0).collect();
        let files: Vec<_> = (0..60).map(|i| c.look(dirs[i % 12], &format!("f{i}")).unwrap().0).collect();
        std::thread::sleep(TRIM_TIME);
        for (i, &node) in files.iter().enumerate() {
            let Reply::Attr(attr) = c.call(&Request::Getattr { node }).unwrap() else { panic!() };
            assert_eq!((attr.size, attr.uid), (file(i).len() as u64, ALICE));
            let fh = c.open(node, libc::O_RDONLY).unwrap();
            assert_eq!(c.get(fh, 0, 100), file(i));
            c.call(&Request::Release { fh }).unwrap();
            // Its number stays the same, whichever way it comes back.
            assert_eq!(c.look(dirs[i % 12], &format!("f{i}")).unwrap().0, node);
        }
        // Changes go to the right file, and so do names.
        let set = SetAttr { valid: SET_MODE, mode: 0o600, ..SetAttr::default() };
        c.call(&Request::Setattr { node: files[7], set, fh: None }).unwrap();
        assert_eq!(c.look(dirs[7], "f7").unwrap().1.mode & 0o777, 0o600);
        let (parent, newparent) = (dirs[8], dirs[9]);
        c.call(&Request::Rename { parent, name: b"f8".to_vec(), newparent, newname: b"moved".to_vec() }).unwrap();
        assert_eq!(c.look(dirs[9], "moved").unwrap().0, files[8]);
        let fh = c.open(files[8], libc::O_RDWR).unwrap();
        c.call(&Request::Write { fh, off: 0, len: 5, append: false, delayed: false }).unwrap();
        for req in [Request::Flush { fh }, Request::Fsync { fh, datasync: false }, Request::Release { fh }] {
            c.call(&req).unwrap();
        }

        // What we delete stays until the guest is done with it. Like the guest,
        // look for it first, which opens it.
        c.look(dirs[1], "f1").unwrap();
        c.call(&Request::Unlink { parent: dirs[1], name: b"f1".to_vec() }).unwrap();
        let empty = c.dir(top, "empty");
        c.call(&Request::Rmdir { parent: top, name: b"empty".to_vec() }).unwrap();
        for node in files.iter().skip(2).copied() {
            c.call(&Request::Getattr { node }).unwrap();
        }
        // Long enough for Ceph to clean up, were they closed.
        std::thread::sleep(Duration::from_secs(4));
        for node in [files[1], empty] {
            let Reply::Attr(attr) = c.call(&Request::Getattr { node }).unwrap() else { panic!() };
            assert_eq!(attr.nlink, 0);
        }

        // A file that another client deletes is gone once Ceph has cleaned up.
        let other = Broker::start(ALICE, &[]);
        let o = other.connect();
        let parent = o.walk(&format!("alice/{name}/d2"));
        o.call(&Request::Unlink { parent, name: b"f2".to_vec() }).unwrap();
        if let Err(e) = c.open(files[2], libc::O_RDONLY) {
            assert_eq!(e.raw_os_error(), Some(libc::ESTALE));
        }
    }
}

#[test]
#[ignore = "needs a cluster"]
fn quotas_hold_below_closed_directories() {
    let b = Broker::start(ALICE, &[&["--path", "tight"][..], &FORGETFUL].concat());
    // Ceph compares each write with a use that it learns of late.
    let grow = |c: &Client, node, off| {
        let fh = c.open(node, libc::O_RDWR).unwrap();
        let r = c.call(&Request::Write { fh, off, len: 1, append: false, delayed: false });
        c.call(&Request::Release { fh }).unwrap();
        r
    };
    let c = b.connect();
    let deep = c.dir(c.dir(ROOT_NODE, "deep"), "deeper");
    let node = c.put(deep, "big", b"");
    for i in 0..20 {
        c.put(deep, &format!("f{i}"), b"");
    }
    grow(&c, node, 1000).unwrap();
    assert_eq!(errno(grow(&c, node, 9 << 20)), libc::EDQUOT);

    // The same where the quota is not on the root but on a directory below it.
    let b = Broker::start(ALICE, &FORGETFUL);
    let c = b.connect();
    let deep = c.walk("tight/deep/deeper");
    let node = c.look(deep, "big").unwrap().0;
    let elsewhere = c.dir(c.walk("alice"), "elsewhere");
    for i in 0..40 {
        c.dir(elsewhere, &format!("d{i}"));
    }
    std::thread::sleep(TRIM_TIME);
    grow(&c, node, 2000).unwrap();
    assert_eq!(errno(grow(&c, node, 9 << 20)), libc::EDQUOT);
}

/// The guest may keep a file open and forget how it got there.
#[test]
#[ignore = "needs a cluster"]
fn quotas_hold_below_forgotten_directories() {
    let b = Broker::start(ALICE, &FORGETFUL);
    let c = b.connect();
    let small = c.look(ROOT_NODE, "limited").unwrap().0;
    let dir = c.dir(small, "dir");
    let node = c.put(dir, "big", b"");
    let fh = c.open(node, libc::O_RDWR).unwrap();
    let write = |off| c.call(&Request::Write { fh, off, len: 1, append: false, delayed: false });
    write(1000).unwrap();
    assert_eq!(errno(write(9 << 20)), libc::EDQUOT);
    c.call(&Request::Forget { nodes: vec![(node, 100), (dir, 100), (small, 100)] }).unwrap();
    let elsewhere = c.dir(c.walk("alice"), "forgotten");
    for i in 0..40 {
        c.dir(elsewhere, &format!("d{i}"));
    }
    std::thread::sleep(TRIM_TIME);
    assert_eq!(errno(write(9 << 20)), libc::EDQUOT);
}

#[test]
#[ignore = "needs a cluster"]
fn taken_names_stay_as_they_are() {
    let b = Broker::start(ALICE, &["--path", "alice"]);
    let c = b.connect();
    let top = c.dir(ROOT_NODE, "taken");
    let whole = Broker::start(ALICE, &[]);
    let w = whole.connect();
    let drop_dir = w.walk("drop");
    let file = c.put(top, "file", b"");
    c.dir(top, "dir");
    for (name, target) in [("near", "nothing"), ("up", "../../drop/new"), ("far", "/drop/new"), ("top", "/shared/drop/new"), ("loop", "loop")] {
        c.call(&Request::Symlink { parent: top, name: name.into(), target: target.into() }).unwrap();
    }
    let make = |name: &str| {
        let (parent, name) = (top, name.as_bytes().to_vec());
        [
            Request::Mkdir { parent, name: name.clone(), mode: 0o755 },
            Request::Mknod { parent, name: name.clone(), mode: libc::S_IFREG | 0o644 },
            Request::Mknod { parent, name: name.clone(), mode: libc::S_IFIFO | 0o644 },
            Request::Symlink { parent, name: name.clone(), target: b"x".to_vec() },
            Request::Link { node: file, newparent: parent, newname: name.clone() },
            Request::Create { parent, name, mode: 0o644, flags: (libc::O_RDWR | libc::O_EXCL) as u32 },
        ]
    };
    for name in ["file", "dir", "near", "up", "far", "top", "loop"] {
        for req in make(name) {
            assert_eq!(errno(c.call(&req)), libc::EEXIST, "{req:?}");
        }
    }
    assert_eq!(errno(c.look(top, "nothing")), libc::ENOENT);
    assert_eq!(errno(w.look(drop_dir, "new")), libc::ENOENT);

    // Nor when the name is taken at the same moment.
    std::thread::scope(|s| {
        let names = || (0..150).map(|i| format!("race{i}").into_bytes());
        s.spawn(move || {
            let c = &c;
            std::thread::scope(|s| {
                s.spawn(|| {
                    for name in names() {
                        let target = b"../../drop/new".to_vec();
                        let _ = c.call(&Request::Symlink { parent: top, name, target });
                    }
                });
                s.spawn(|| {
                    for name in names() {
                        let _ = c.call(&Request::Mkdir { parent: top, name, mode: 0o755 });
                    }
                });
            });
        });
    });
    assert_eq!(errno(w.look(drop_dir, "new")), libc::ENOENT);
}

/// These cannot be found again, so they stay open and count towards a limit.
#[test]
#[ignore = "needs a cluster"]
fn snapshots_stay_open() {
    let b = Broker::start(ALICE, &["--root", "/projects", "--max-open-nodes", "6", "--lanes", "1"]);
    let c = b.connect();
    let live = c.walk("hers/file");
    let old = c.walk(".snap/all");
    let nodes: Vec<_> = ["hers/file", "open/file", "note"].map(|p| p.split('/').fold(old, |n, f| c.look(n, f).unwrap().0)).into();
    let fh = c.open(live, libc::O_RDWR).unwrap();
    c.call(&Request::Write { fh, off: 0, len: 50, append: false, delayed: false }).unwrap();
    c.call(&Request::Release { fh }).unwrap();
    for (node, text) in nodes.iter().zip(["hers", "open", "note"]) {
        let fh = c.open(*node, libc::O_RDONLY).unwrap();
        assert_eq!(c.get(fh, 0, 100), text.as_bytes());
    }
    let all = (0..300).find_map(|i| c.look(old, &format!("closed-{i:03}")).err());
    assert_eq!(all.unwrap().raw_os_error(), Some(libc::ENFILE));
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
        Request::Setattr { node: file, set, fh: None },
        Request::Open { node: file, flags: libc::O_RDWR as u32 },
        Request::Open { node: file, flags: (libc::O_RDONLY | libc::O_TRUNC) as u32 },
        Request::Unlink { parent: dir, name: b"secret".to_vec() },
        Request::Create { parent: dir, name: b"n".to_vec(), mode: 0o600, flags: 0 },
        Request::Write { fh, off: 0, len: 1, append: false, delayed: false },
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
    let set_mode = |mode| {
        let set = SetAttr { valid: SET_MODE, mode, ..SetAttr::default() };
        c.call(&Request::Setattr { node, set, fh: None }).unwrap();
    };
    set_mode(0o200);
    assert_eq!(errno(get("user.colour", 100)), libc::EACCES);
    set_mode(0o600);
    // They are part of the contents, so not for all who can find the file.
    let bob = Broker::start(BOB, &[]);
    let o = bob.connect();
    for (path, want) in [("private", None), ("public", Some(b"note".to_vec())), ("acl-alice", Some(b"note".to_vec()))] {
        let (name, value) = (b"user.note".to_vec(), b"note".to_vec());
        let path = format!("bob-open/{path}");
        o.call(&Request::Setxattr { node: o.walk(&path), name: name.clone(), value, flags: 0 }).unwrap();
        let got = c.call(&Request::Getxattr { node: c.walk(&path), name, size: 100 });
        match want {
            Some(value) => assert_eq!(got.unwrap(), Reply::Bytes(value)),
            None => assert_eq!(errno(got), libc::EACCES),
        }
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

#[test]
#[ignore = "needs a cluster"]
fn appends_go_to_the_real_end() {
    let (one, two) = (Broker::start(ALICE, &[]), Broker::start(ALICE, &[]));
    let (a, b) = (one.connect(), two.connect());
    let node = a.put(a.walk("alice"), "log", b"");
    let flags = libc::O_WRONLY | libc::O_APPEND;
    let clients = [(&a, a.open(node, flags).unwrap()), (&b, b.open(b.walk("alice/log"), flags).unwrap())];
    let mut want = String::new();
    for i in 0..40 {
        let (c, fh) = clients[i % 2];
        let line = format!("line {i}\n");
        let mut lane = c.hold();
        lane.shared().write_all_at(line.as_bytes(), 0).unwrap();
        // As if the guest had never heard of the other's lines.
        let req = Request::Write { fh, off: 0, len: line.len() as u32, append: true, delayed: false };
        assert_eq!(lane.call(&req).unwrap(), Reply::Count(line.len() as u64));
        want += &line;
    }
    let fh = a.open(node, libc::O_RDONLY).unwrap();
    assert_eq!(String::from_utf8(a.get(fh, 0, 10_000)).unwrap(), want);
}

#[test]
#[ignore = "needs a cluster"]
fn lost_writes_are_reported_to_every_open_file() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let node = c.put(c.walk("alice"), "lost", b"");
    let open = || c.open(node, libc::O_RDWR).unwrap();
    let (writer, flusher, reader) = (open(), open(), c.open(node, libc::O_RDONLY).unwrap());
    let Reply::Bytes(id) = c.call(&Request::Getxattr { node, name: b"ceph.client_id".to_vec(), size: 100 }).unwrap()
    else {
        panic!()
    };
    let id = String::from_utf8(id).unwrap();
    let id = id.trim_start_matches(|c: char| !c.is_ascii_digit());
    let lane = |req| c.hold().call(&req);
    assert_eq!(lane(Request::Write { fh: writer, off: 0, len: 100_000, append: false, delayed: false }).unwrap(), Reply::Count(100_000));
    for fh in [writer, flusher, reader] {
        assert_eq!(c.call(&Request::Flush { fh }).unwrap(), Reply::Ok);
    }
    let out = Command::new("ceph").args(["tell", "mds.a", "client", "evict", &format!("id={id}")]).output().unwrap();
    assert!(out.status.success(), "{out:?}");

    assert!(c.call(&Request::Fsync { fh: writer, datasync: false }).is_err());
    assert!(c.call(&Request::Flush { fh: flusher }).is_err(), "close() should fail");
    assert_eq!(c.call(&Request::Flush { fh: reader }).unwrap(), Reply::Ok);
}

/// Run `f` against a broker and return what it reports at the end.
fn report(extra: &[&str], f: impl FnOnce(&Broker, &Client)) -> String {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let n = NEXT.fetch_add(1, Ordering::Relaxed);
    let path = format!("/tmp/broker-report-{}-{n}", std::process::id());
    std::fs::write(&path, "").unwrap();
    let mut b = Broker::start(ALICE, &[&["--report", &path], extra].concat());
    let c = b.connect();
    f(&b, &c);
    drop(c);
    b.wait();
    let text = std::fs::read_to_string(&path).unwrap();
    std::fs::remove_file(path).unwrap();
    text.trim().into()
}

fn evict(c: &Client, node: u64) {
    let get = Request::Getxattr { node, name: b"ceph.client_id".to_vec(), size: 100 };
    let Reply::Bytes(id) = c.call(&get).unwrap() else { panic!() };
    let id = String::from_utf8(id).unwrap();
    let id = id.trim_start_matches(|c: char| !c.is_ascii_digit());
    let out = Command::new("ceph").args(["tell", "mds.a", "client", "evict", &format!("id={id}")]).output().unwrap();
    assert!(out.status.success(), "{out:?}");
}

#[test]
#[ignore = "needs a cluster"]
fn reports_whether_everything_reached_ceph() {
    // Mistakes of the job's own, and a quota that it was told about.
    let ok = report(&[], |_, c| {
        let home = c.walk("alice");
        let fh = c.open(c.put(home, "reported", b"data"), libc::O_RDWR).unwrap();
        c.call(&Request::Unlink { parent: home, name: b"reported".to_vec() }).unwrap();
        c.call(&Request::Write { fh, off: 0, len: 10, append: false, delayed: false }).unwrap();
        c.call(&Request::Release { fh }).unwrap();
        assert_eq!(errno(c.look(home, "nothing")), libc::ENOENT);
        assert_eq!(errno(c.look(c.walk("bob"), "secret")), libc::EACCES);
        let small = c.walk("small");
        let create = Request::Create { parent: small, name: b"f".to_vec(), mode: 0o644, flags: libc::O_RDWR as u32 };
        let Reply::Created { fh, .. } = c.call(&create).unwrap() else { panic!() };
        let write = |i: u64| c.call(&Request::Write { fh, off: i << 20, len: 1 << 20, append: false, delayed: false });
        let full = (0..64).find_map(|i| write(i).err()).expect("no quota");
        assert_eq!(full.raw_os_error(), Some(libc::EDQUOT));
        c.call(&Request::Flush { fh }).unwrap();
    });
    assert_eq!(ok, "ok");
    assert_eq!(report(&[], |_, _| {}), "ok");

    // Written and closed, then lost.
    let lost = report(&[], |_, c| {
        let node = c.put(c.walk("alice"), "lost-later", b"");
        let fh = c.open(node, libc::O_RDWR).unwrap();
        c.call(&Request::Write { fh, off: 0, len: 100_000, append: false, delayed: false }).unwrap();
        evict(c, node);
        // As when the VM stops: nobody asks how it went.
        c.call(&Request::Release { fh }).unwrap();
    });
    assert!(lost.contains("data was lost after a file was closed"), "{lost:?}");

    // Nothing to write, but Ceph has thrown us out.
    let out = report(&[], |_, c| evict(c, c.walk("alice")));
    assert!(out.contains("cannot write data back"), "{out:?}");

    let many = report(&["--max-nodes", "2"], |_, c| {
        assert_eq!(errno(c.call(&Request::Mkdir { parent: c.walk("alice"), name: b"x".to_vec(), mode: 0o755 })), libc::ENFILE);
    });
    assert!(many.contains("Too many open files"), "{many:?}");
}

#[test]
#[ignore = "needs a cluster"]
fn requests_that_make_no_sense_are_refused() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let top = c.dir(c.walk("alice"), "odd");
    let file = c.put(top, "file", b"data");
    let Reply::Entry { node: fifo, .. } =
        c.call(&Request::Mknod { parent: top, name: b"fifo".to_vec(), mode: libc::S_IFIFO | 0o644 }).unwrap()
    else {
        panic!()
    };
    assert_eq!(errno(c.open(top, libc::O_RDONLY)), libc::EISDIR);
    assert_eq!(errno(c.open(fifo, libc::O_RDONLY)), libc::ENXIO);
    for flags in [libc::O_ACCMODE, libc::O_ACCMODE | libc::O_TRUNC] {
        assert_eq!(errno(c.open(file, flags)), libc::EINVAL);
        let (name, flags) = (b"new".to_vec(), flags as u32);
        assert_eq!(errno(c.call(&Request::Create { parent: top, name, mode: 0o644, flags })), libc::EINVAL);
    }
    let name = || b"x".to_vec();
    for req in [
        Request::Lookup { parent: file, name: name() },
        Request::Mkdir { parent: file, name: name(), mode: 0o755 },
        Request::Mknod { parent: file, name: name(), mode: libc::S_IFREG | 0o644 },
        Request::Create { parent: file, name: name(), mode: 0o644, flags: libc::O_RDWR as u32 },
        Request::Symlink { parent: file, name: name(), target: name() },
        Request::Unlink { parent: file, name: name() },
        Request::Rmdir { parent: file, name: name() },
        Request::Rename { parent: top, name: b"fifo".to_vec(), newparent: file, newname: name() },
        Request::Link { node: file, newparent: file, newname: name() },
        Request::Opendir { node: file },
    ] {
        assert_eq!(errno(c.call(&req)), libc::ENOTDIR, "{req:?}");
    }
    assert_eq!(errno(c.call(&Request::Link { node: top, newparent: top, newname: name() })), libc::EPERM);

    let set = SetAttr { valid: SET_SIZE, size: 5, ..Default::default() };
    assert_eq!(errno(c.call(&Request::Setattr { node: top, set, fh: None })), libc::EISDIR);
    assert_eq!(errno(c.call(&Request::Setattr { node: fifo, set, fh: None })), libc::EINVAL);

    // Snapshots do not change.
    let snaps = c.look(top, ".snap").unwrap().0;
    let snap = c.dir(snaps, "s");
    let old = c.look(snap, "file").unwrap().0;
    let fh = c.open(old, libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 10), b"data");
    assert_eq!(errno(c.call(&Request::Write { fh, off: 0, len: 4, append: false, delayed: false })), libc::EBADF);
    assert_eq!(errno(c.call(&Request::Fallocate { fh, mode: 0, off: 0, len: 4 })), libc::EBADF);
    assert_eq!(errno(c.open(old, libc::O_RDWR)), libc::EROFS);
    let create = Request::Create { parent: snap, name: name(), mode: 0o644, flags: libc::O_RDWR as u32 };
    assert_eq!(errno(c.call(&create)), libc::EROFS);
    c.call(&Request::Release { fh }).unwrap();
    c.call(&Request::Rmdir { parent: snaps, name: b"s".to_vec() }).unwrap();
    c.call(&Request::Getattr { node: top }).unwrap();
}

#[test]
#[ignore = "needs a cluster"]
fn acls_and_setgid_follow_linux() {
    let b = Broker::start(ALICE, &["--groups", PROJECT]);
    let c = b.connect();
    let other = c.walk("bob-open/acl-other");
    assert_eq!(errno(c.open(other, libc::O_RDONLY)), libc::EACCES);
    let ours = c.walk("bob-open/acl-alice");
    let fh = c.open(ours, libc::O_RDONLY).unwrap();
    assert_eq!(c.get(fh, 0, 100), b"for alice");
    assert_eq!(errno(c.open(ours, libc::O_RDWR)), libc::EACCES);

    let make = |c: &Client, name: &str| {
        let parent = c.walk("drop");
        let create =
            Request::Create { parent, name: name.into(), mode: 0o2755, flags: libc::O_WRONLY as u32 };
        let Reply::Created { attr: a, .. } = c.call(&create).unwrap() else { panic!() };
        let mknod = Request::Mknod { parent, name: format!("{name}2").into(), mode: libc::S_IFREG | 0o2755 };
        let Reply::Entry { attr: b, .. } = c.call(&mknod).unwrap() else { panic!() };
        assert_eq!((a.gid, b.gid), (2000, 2000));
        (a.mode & 0o7777, b.mode & 0o7777)
    };
    assert_eq!(make(&c, "member"), (0o2755, 0o2755));
    let outsider = Broker::start(ALICE, &[]);
    assert_eq!(make(&outsider.connect(), "outsider"), (0o755, 0o755));
}

#[test]
#[ignore = "needs a cluster"]
fn others_may_only_clear_setuid_and_setgid() {
    let b = Broker::start(ALICE, &["--groups", PROJECT]);
    let c = b.connect();
    let chmod = |node, mode| {
        let set = SetAttr { valid: SET_MODE, mode, ..Default::default() };
        c.call(&Request::Setattr { node, set, fh: None })
    };
    // Bob's, but writable by the project.
    let tool = c.walk("project/tool");
    for mode in [0o777, 0o6777, 0o7775, 0o755] {
        assert_eq!(errno(chmod(tool, mode)), libc::EPERM, "{mode:o}");
    }
    let Reply::Attr(a) = chmod(tool, 0o100775).unwrap() else { panic!() };
    assert_eq!(a.mode, 0o100775);
    assert_eq!(errno(chmod(tool, 0o4775)), libc::EPERM);
    assert_eq!(errno(chmod(c.walk("bob-open/tool"), 0o755)), libc::EACCES);

    // The umask is the guest's business.
    let parent = c.walk("alice");
    let made = c.call(&Request::Mkdir { parent, name: b"open".to_vec(), mode: 0o777 }).unwrap();
    let Reply::Entry { attr, .. } = made else { panic!() };
    assert_eq!(attr.mode & 0o7777, 0o777);
}

#[test]
#[ignore = "needs a cluster"]
fn limits_fail_before_anything_changes() {
    let b = Broker::start(ALICE, &["--max-nodes", "6", "--max-handles", "4", "--max-dirs", "2"]);
    let c = b.connect();
    let top = c.dir(c.walk("alice"), "limits");
    let opendir = || c.call(&Request::Opendir { node: top });
    let Reply::Handle(first) = opendir().unwrap() else { panic!() };
    opendir().unwrap();
    assert_eq!(errno(opendir()), libc::ENFILE);
    c.call(&Request::Release { fh: first }).unwrap();
    opendir().unwrap();

    // Root, alice and limits are remembered already, and two handles are open.
    for name in ["a", "b", "c"] {
        c.put(top, name, b"");
    }
    let name = || b"late".to_vec();
    for req in [
        Request::Create { parent: top, name: name(), mode: 0o644, flags: libc::O_RDWR as u32 },
        Request::Mkdir { parent: top, name: name(), mode: 0o755 },
        Request::Symlink { parent: top, name: name(), target: name() },
        Request::Mknod { parent: top, name: name(), mode: libc::S_IFREG | 0o644 },
    ] {
        assert_eq!(errno(c.call(&req)), libc::ENFILE, "{req:?}");
    }
    assert_eq!(errno(c.look(top, "late")), libc::ENOENT);
}

#[test]
#[ignore = "needs a cluster"]
fn open_files_keep_their_rights_and_see_their_data() {
    let b = Broker::start(ALICE, &[]);
    let c = b.connect();
    let home = c.walk("alice");
    // As cp and tar do for read-only files.
    let create = Request::Create { parent: home, name: b"ro".to_vec(), mode: 0o444, flags: libc::O_RDWR as u32 };
    let Reply::Created { node, fh, .. } = c.call(&create).unwrap() else { panic!() };
    let set = SetAttr { valid: SET_SIZE, size: 5000, ..Default::default() };
    assert_eq!(errno(c.call(&Request::Setattr { node, set, fh: None })), libc::EACCES);
    let reader = c.open(node, libc::O_RDONLY).unwrap();
    assert_eq!(errno(c.call(&Request::Setattr { node, set, fh: Some(reader) })), libc::EACCES);
    let elsewhere = c.open(c.put(home, "rw", b""), libc::O_RDWR).unwrap();
    assert_eq!(errno(c.call(&Request::Setattr { node, set, fh: Some(elsewhere) })), libc::EACCES);
    let Reply::Attr(a) = c.call(&Request::Setattr { node, set, fh: Some(fh) }).unwrap() else { panic!() };
    assert_eq!(a.size, 5000);

    // Mixing direct and buffered access.
    let node = c.put(home, "direct", &[b'1'; 8192]);
    let reader = c.open(node, libc::O_RDONLY).unwrap();
    assert_eq!(c.get(reader, 0, 8192), [b'1'; 8192]);
    let direct = c.open(node, libc::O_RDWR | libc::O_DIRECT).unwrap();
    let mut lane = c.hold();
    lane.shared().write_all_at(&[b'2'; 4096], 0).unwrap();
    lane.call(&Request::Write { fh: direct, off: 0, len: 4096, append: false, delayed: false }).unwrap();
    drop(lane);
    assert_eq!(c.get(reader, 0, 4096), [b'2'; 4096]);
}

#[test]
#[ignore = "needs a cluster"]
fn stops_while_still_mounting() {
    let dir = PathBuf::from(format!("/tmp/broker-test-{}-stop", std::process::id()));
    std::fs::create_dir(&dir).unwrap();
    std::fs::set_permissions(&dir, PermissionsExt::from_mode(0o755)).unwrap();
    // An address kept for documentation, so nothing answers.
    let conf = dir.with_extension("conf");
    std::fs::write(&conf, "[global]\nmon_host = [v2:192.0.2.1:3300]\n").unwrap();
    let mut child = Command::new(env!("CARGO_BIN_EXE_cephfs-broker"))
        .args(["--uid", "1001", "--gid", "1001", "--id", "admin", "--root", "/shared"])
        .args(["--keyring", "/etc/ceph/ceph.client.admin.keyring", "--run-as-uid", RUN_AS, "--run-as-gid", RUN_AS])
        .arg("--placeholder")
        .arg(&dir)
        .arg("--conf")
        .arg(&conf)
        .spawn()
        .unwrap();
    std::thread::sleep(Duration::from_secs(2));
    assert!(child.try_wait().unwrap().is_none());
    let start = Instant::now();
    unsafe { libc::kill(child.id() as i32, libc::SIGTERM) };
    assert!(child.wait().unwrap().success());
    assert!(start.elapsed() < Duration::from_secs(2));
    let _ = std::fs::remove_dir_all(&dir);
    let _ = std::fs::remove_file(&conf);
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

#[test]
#[ignore = "needs a cluster"]
fn mount_flags_hide_what_they_forbid() {
    let mode = |c: &Client, node| {
        let Reply::Attr(a) = c.call(&Request::Getattr { node }).unwrap() else { panic!() };
        a.mode
    };
    let chmod = |c: &Client, node, mode| {
        let set = SetAttr { valid: SET_MODE, mode, ..Default::default() };
        let Reply::Attr(a) = c.call(&Request::Setattr { node, set, fh: None }).unwrap() else { panic!() };
        a.mode & 0o7777
    };
    let plain = Broker::start(ALICE, &["--groups", PROJECT]);
    let plain = plain.connect();
    let flagged = Broker::start(ALICE, &["--groups", PROJECT, "--nosuid", "--nodev", "--noexec"]);
    let flagged = flagged.connect();
    assert_eq!(mode(&plain, plain.walk("bob-open/tool")), 0o106755);
    assert_eq!(mode(&flagged, flagged.walk("bob-open/tool")), 0o100644);
    // Directories are as they were.
    assert_eq!(mode(&flagged, flagged.walk("project")), 0o42770);

    let home = flagged.walk("alice");
    flagged.put(home, "flagged", b"x");
    let (seen, real) = (flagged.walk("alice/flagged"), plain.walk("alice/flagged"));
    assert_eq!((chmod(&flagged, seen, 0o755), mode(&plain, real)), (0o644, 0o100755));
    // As "chmod g+w" would, from what it sees.
    assert_eq!((chmod(&flagged, seen, 0o664), mode(&plain, real)), (0o664, 0o100775));
    assert_eq!((chmod(&flagged, seen, 0o600), mode(&plain, real)), (0o600, 0o100700));

    // The guest does not know that there is something to clear before it writes
    // to a colleague's file.
    let tool = flagged.walk("project/tool3");
    let opened = flagged.call(&Request::Open { node: tool, flags: libc::O_WRONLY as u32 }).unwrap();
    let Reply::Handle(fh) = opened else { panic!() };
    flagged.call(&Request::Write { fh, off: 0, len: 1, append: false, delayed: false }).unwrap();
    flagged.call(&Request::Fsync { fh, datasync: false }).unwrap();
    assert_eq!(mode(&plain, plain.walk("project/tool3")) & 0o6000, 0);
}
