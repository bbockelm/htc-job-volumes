//! Volumes are used with the rights of the container's user, whoever the guest
//! says is asking. Needs the privileges of dev/run.

#![allow(dead_code)]

#[path = "../src/ids.rs"]
mod ids;
#[path = "../src/job.rs"]
mod job;
#[path = "../src/mux.rs"]
mod mux;

use cephfs_proto::{sock, SOCKET_NAME};
use std::ffi::CStr;
use std::fs::{create_dir_all, read_dir, set_permissions, symlink_metadata, write};
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{chown, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Instant;
use virtiofsd::filename::{FileName, LookupName};
use virtiofsd::filesystem::*;
use virtiofsd::fuse::SetattrIn;
use virtiofsd::passthrough::{Config, PassthroughFs};

type Mux = mux::Mux<PassthroughFs>;

const JOB: u32 = 1001;
const OTHER: u32 = 1002;
const TEAM: u32 = 2000;
const STRANGERS: u32 = 3000;

struct Share(PathBuf);

impl Drop for Share {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn own(path: &Path, uid: u32, gid: u32, mode: u32) {
    chown(path, Some(uid), Some(gid)).unwrap();
    set_permissions(path, PermissionsExt::from_mode(mode)).unwrap();
}

fn dir(path: PathBuf, uid: u32, gid: u32, mode: u32) {
    create_dir_all(&path).unwrap();
    own(&path, uid, gid, mode);
}

fn file(path: PathBuf, uid: u32, gid: u32, mode: u32) {
    write(&path, "x").unwrap();
    own(&path, uid, gid, mode);
}

/// `top` is where volumes go below the share, `uid` the container's user.
fn setup(name: &str, top: &str, uid: u32) -> (Share, Mux) {
    let base = PathBuf::from(format!("/tmp/volumes-test-{}-{name}", std::process::id()));
    let bundle = base.join("c0ffee");
    create_dir_all(&bundle).unwrap();
    let user = format!(r#"{{"process":{{"user":{{"uid":{uid},"gid":{uid},"additionalGids":[{TEAM}]}}}}}}"#);
    write(bundle.join("config.json"), user).unwrap();

    let root = base.join("share");
    let top = root.join(top);
    // Explicitly, as virtiofsd clears the umask of the whole process.
    dir(top.join("c0ffee"), 0, 0, 0o755);
    dir(top.join("c0ffee/rootfs"), 0, 0, 0o755);
    file(top.join("c0ffee/rootfs/shadow"), 0, 0, 0o600);
    // Only root gets as far as the volumes.
    dir(top.join("c0ffee-1-home"), JOB, JOB, 0o700);
    file(top.join("c0ffee-1-home/mine"), JOB, JOB, 0o600);
    file(top.join("c0ffee-1-home/other"), OTHER, OTHER, 0o600);
    dir(top.join("c0ffee-1-home/rootfs"), OTHER, OTHER, 0o700);
    dir(top.join("c0ffee-2-data"), 0, 0, 0o755);
    dir(top.join("c0ffee-2-data/other"), OTHER, OTHER, 0o700);
    dir(top.join("c0ffee-2-data/team"), OTHER, TEAM, 0o770);
    dir(top.join("c0ffee-2-data/strangers"), OTHER, STRANGERS, 0o770);
    let placeholder = top.join("c0ffee-3-ceph");
    dir(placeholder.clone(), 0, 0, 0o755);
    let fd = sock::seqpacket().unwrap();
    let (addr, len) = sock::address(placeholder.join(SOCKET_NAME).as_os_str().as_bytes()).unwrap();
    let addr = (&addr as *const libc::sockaddr_un).cast();
    assert_eq!(unsafe { libc::bind(fd.as_raw_fd(), addr, len) }, 0);
    own(&root, 0, 0, 0o700);

    let fs = || {
        let root_dir = root.to_str().unwrap().to_string();
        PassthroughFs::new(Config { root_dir, guest_fd_limit: 10_000, ..Default::default() }).unwrap()
    };
    let volumes = job::Job::find(&bundle).unwrap().map(|job| (fs(), job));
    assert_eq!(volumes.is_some(), uid != 0);
    let m = mux::Mux::new(fs(), volumes, root.clone(), false, true, false, no_ids());
    m.init(FsOptions::all()).unwrap();
    (Share(base), m)
}

fn no_ids() -> ids::Ids {
    ids::Ids::new((None, None), vec![], vec![]).unwrap()
}

fn ctx(uid: u32, gid: u32) -> Context {
    Context { uid: uid.into(), gid: gid.into(), pid: 1 }
}

fn errno<T>(r: std::io::Result<T>) -> Result<T, i32> {
    r.map_err(|e| e.raw_os_error().unwrap())
}

fn look(m: &Mux, parent: u64, path: &str) -> Result<u64, i32> {
    path.split('/').filter(|n| !n.is_empty()).try_fold(parent, |parent, name| {
        let name = std::ffi::CString::new(name).unwrap();
        let name = LookupName::try_new(parent, name.to_bytes_with_nul()).unwrap();
        // The guest claims to be root.
        errno(m.lookup(ctx(0, 0), parent, name)).map(|e| e.inode)
    })
}

fn name(name: &CStr) -> FileName<'_> {
    FileName::try_from(name.to_bytes_with_nul()).unwrap()
}

fn open(m: &Mux, inode: u64, flags: i32) -> Result<(), i32> {
    errno(m.open(ctx(0, 0), inode, false, flags as u32)).map(drop)
}

fn make(m: &Mux, c: Context, parent: u64, called: &CStr, sup_gids: Vec<u32>) -> Result<u64, i32> {
    let ext = Extensions { sup_gids: sup_gids.into_iter().map(Into::into).collect(), ..Default::default() };
    let flags = (libc::O_CREAT | libc::O_EXCL | libc::O_RDWR) as u32;
    errno(m.create(c, parent, name(called), 0o644, false, flags, 0, ext)).map(|(e, ..)| e.inode)
}

fn assert_root() {
    let status = std::fs::read_to_string("/proc/thread-self/status").unwrap();
    let get = |key: &str| status.lines().find_map(|l| l.strip_prefix(key)).unwrap().trim().to_owned();
    assert_eq!((get("Uid:").as_str(), get("Gid:").as_str()), ("0\t0\t0\t0", "0\t0\t0\t0"));
    assert_eq!(get("Groups:"), TEAM.to_string());
    assert_eq!(get("CapEff:"), get("CapPrm:"));
}

fn check(layout: &str, top: &str) {
    let (share, m) = setup(layout, top, JOB);
    let on_host = |path: &str| share.0.join("share").join(top).join(path);
    let top = look(&m, ROOT_ID, top).unwrap();

    // The image is still root's.
    let image = look(&m, top, "c0ffee/rootfs").unwrap();
    open(&m, look(&m, image, "shadow").unwrap(), libc::O_RDWR).unwrap();
    make(&m, ctx(0, 0), image, c"new", vec![]).unwrap();
    assert_eq!(symlink_metadata(on_host("c0ffee/rootfs/new")).unwrap().uid(), 0);
    make(&m, ctx(55, 55), look(&m, top, "c0ffee").unwrap(), c"denied", vec![]).unwrap_err();
    let team = look(&m, top, "c0ffee-2-data/team").unwrap();
    look(&m, team, "x").unwrap_err();
    // This takes away the thread's groups, which it needs again later.
    make(&m, ctx(55, 55), image, c"denied", vec![TEAM, STRANGERS]).unwrap_err();

    let home = look(&m, top, "c0ffee-1-home").unwrap();
    let mine = look(&m, home, "mine").unwrap();
    open(&m, mine, libc::O_RDWR).unwrap();
    let other = look(&m, home, "other").unwrap();
    assert_eq!(open(&m, other, libc::O_RDONLY), Err(libc::EACCES));
    let attr = SetattrIn { uid: JOB.into(), gid: JOB.into(), mode: 0o777, ..Default::default() };
    for valid in [SetattrValid::UID, SetattrValid::MODE] {
        assert_eq!(errno(m.setattr(ctx(0, 0), other, attr, None, valid)).err(), Some(libc::EPERM));
    }
    // A directory with the name of an image's is not one.
    let fake = look(&m, home, "rootfs").unwrap();
    assert_eq!(make(&m, ctx(OTHER, OTHER), fake, c"x", vec![]), Err(libc::EACCES));

    let data = look(&m, top, "c0ffee-2-data").unwrap();
    assert_eq!(make(&m, ctx(0, 0), data, c"x", vec![]), Err(libc::EACCES));
    let hidden = look(&m, data, "other").unwrap();
    assert_eq!(errno(m.opendir(ctx(0, 0), hidden, 0)).err(), Some(libc::EACCES));
    assert_eq!(look(&m, hidden, "x"), Err(libc::EACCES));
    assert_eq!(make(&m, ctx(OTHER, OTHER), hidden, c"x", vec![]), Err(libc::EACCES));
    let removed = m.rmdir(ctx(0, 0), data, name(c"other"));
    assert_eq!(errno(removed), Err(libc::EACCES));

    // The user's groups count, and only those.
    let team = look(&m, data, "team").unwrap();
    let strangers = look(&m, data, "strangers").unwrap();
    make(&m, ctx(0, 0), team, c"by-root", vec![]).unwrap();
    make(&m, ctx(OTHER, STRANGERS), team, c"by-other", vec![0, STRANGERS]).unwrap();
    make(&m, ctx(JOB, TEAM), team, c"newgrp", vec![]).unwrap();
    assert_eq!(make(&m, ctx(OTHER, STRANGERS), strangers, c"x", vec![STRANGERS]), Err(libc::EACCES));
    for (file, gid) in [("by-root", JOB), ("by-other", JOB), ("newgrp", TEAM)] {
        let meta = symlink_metadata(on_host("c0ffee-2-data/team").join(file)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (JOB, gid), "{file}");
    }
    let made = [
        errno(m.mkdir(ctx(0, 0), home, name(c"d"), 0o755, 0, Extensions::default())),
        errno(m.symlink(ctx(OTHER, 0), c"t", home, name(c"l"), Extensions::default())),
        errno(m.mknod(ctx(0, OTHER), home, name(c"f"), libc::S_IFIFO | 0o644, 0, 0, Extensions::default())),
        errno(m.link(ctx(0, 0), mine, home, name(c"h"))),
    ];
    for (entry, file) in made.into_iter().zip(["d", "l", "f", "h"]) {
        assert_eq!(entry.unwrap().inode, look(&m, home, file).unwrap(), "{file}");
        let meta = symlink_metadata(on_host("c0ffee-1-home").join(file)).unwrap();
        assert_eq!((meta.uid(), meta.gid()), (JOB, JOB), "{file}");
    }
    errno(m.rename(ctx(0, 0), home, name(c"h"), home, name(c"h2"), 0)).unwrap();
    errno(m.unlink(ctx(0, 0), home, name(c"h2"))).unwrap();

    // Not between the two.
    let moved = |a, b| errno(m.rename(ctx(0, 0), a, name(c"new"), b, name(c"y"), 0));
    assert_eq!((moved(image, home), moved(home, image)), (Err(libc::EXDEV), Err(libc::EXDEV)));
    assert_eq!(errno(m.link(ctx(0, 0), mine, image, name(c"y"))).err(), Some(libc::EXDEV));

    // Placeholders stay hidden, also from someone who makes up ids.
    assert_eq!(look(&m, top, "c0ffee-3-ceph"), Err(libc::EIO));
    let volume = 1 << 62;
    assert_eq!(look(&m, volume | ROOT_ID, "c0ffee"), Err(libc::ESTALE));
    for id in 2..2000 {
        assert!(look(&m, id | volume, "c0ffee-3-ceph").is_err(), "{id}");
    }

    m.forget(ctx(0, 0), hidden, 1);
    assert!(errno(m.getattr(ctx(0, 0), hidden, None)).is_err());
    assert_root();
    assert!(read_dir(on_host("c0ffee-2-data/strangers")).unwrap().next().is_none());
}

#[test]
fn volumes_belong_to_the_user() {
    check("go", "");
}

#[test]
fn volumes_belong_to_the_user_with_runtime_rs() {
    check("rs", "passthrough");
}

#[test]
fn a_container_of_root_works_as_root() {
    let (_share, m) = setup("root", "", 0);
    let home = look(&m, ROOT_ID, "c0ffee-1-home").unwrap();
    open(&m, look(&m, home, "other").unwrap(), libc::O_RDWR).unwrap();
    make(&m, ctx(0, 0), look(&m, home, "rootfs").unwrap(), c"x", vec![]).unwrap();
    assert_eq!(look(&m, 1 << 62 | home, "other"), Err(libc::ESTALE));
}

/// `kata_forgets` mounts it as Kata mounts a read-only volume: without the flags.
fn check_flags(top: &str, kata_forgets: bool) {
    let base = PathBuf::from(format!("/tmp/volumes-test-{}-flags-{kata_forgets}", std::process::id()));
    let run = |args: &[&str]| {
        assert!(std::process::Command::new(args[0]).args(&args[1..]).status().unwrap().success(), "{args:?}");
    };
    let (source, bundle, root) = (base.join("source"), base.join("c0ffee"), base.join("share"));
    let volume = root.join(top).join("c0ffee-1-tools");
    for d in [&source, &bundle, &volume, &volume.with_extension("plain")] {
        create_dir_all(d).unwrap();
    }
    let (from, to) = (source.to_str().unwrap(), volume.to_str().unwrap());
    run(&["mount", "-t", "tmpfs", "-o", "nosuid,nodev,noexec", "tmpfs", from]);
    dir(source.join("sub"), JOB, JOB, 0o2755);
    for at in [source.join("sub"), volume.with_extension("plain")] {
        file(at.join("tool"), JOB, JOB, 0o6755);
        run(&["mknod", at.join("null").to_str().unwrap(), "c", "1", "3"]);
    }
    run(&["mount", "--bind", from, to]);
    if kata_forgets {
        run(&["mount", "-o", "remount,bind,ro,suid,dev,exec", to]);
    }
    let config = format!(
        r#"{{"process":{{"user":{{"uid":{JOB},"gid":{JOB}}}}},"mounts":[{{"destination":"/proc","source":"proc"}},{{"source":"{from}"}},{{}}]}}"#
    );
    write(bundle.join("config.json"), config).unwrap();
    let fs = || {
        let root_dir = root.to_str().unwrap().to_string();
        PassthroughFs::new(Config { root_dir, guest_fd_limit: 10_000, xattr: true, ..Default::default() }).unwrap()
    };
    let job = job::Job::find(&bundle).unwrap().unwrap();
    let m = mux::Mux::new(fs(), Some((fs(), job)), root.clone(), false, true, true, no_ids());
    m.init(FsOptions::all()).unwrap();
    let seen = |inode| {
        let (a, _) = m.getattr(ctx(0, 0), inode, None).unwrap();
        (a.mode & 0o7777, a.rdev)
    };
    let top = look(&m, ROOT_ID, top).unwrap();
    let sub = look(&m, top, "c0ffee-1-tools/sub").unwrap();
    let tool = look(&m, sub, "tool").unwrap();
    assert_eq!((seen(sub).0, seen(tool).0), (0o2755, 0o644));
    assert_eq!(seen(look(&m, sub, "null").unwrap()).1, 0);
    let entry = m.lookup(ctx(0, 0), sub, LookupName::try_new(sub, c"tool".to_bytes_with_nul()).unwrap()).unwrap();
    assert_eq!(entry.attr.mode & 0o7777, 0o644);
    let capability = m.getxattr(ctx(0, 0), tool, c"security.capability", 0);
    assert_eq!(errno(capability).err(), Some(libc::ENODATA));

    let chmod = |inode, mode| {
        let attr = SetattrIn { mode, ..Default::default() };
        errno(m.setattr(ctx(0, 0), inode, attr, None, SetattrValid::MODE)).map(|(a, _)| a.mode & 0o7777)
    };
    let real = || symlink_metadata(source.join("sub/tool")).unwrap().mode() & 0o7777;
    if kata_forgets {
        assert_eq!(chmod(tool, 0o600), Err(libc::EROFS));
    } else {
        assert_eq!((chmod(tool, 0o664), real()), (Ok(0o664), 0o775));
    }
    // One volume's flags are not another's.
    let plain = look(&m, top, "c0ffee-1-tools.plain").unwrap();
    let tool = look(&m, plain, "tool").unwrap();
    assert_eq!(seen(tool).0, 0o6755);
    assert_ne!(seen(look(&m, plain, "null").unwrap()).1, 0);
    if !kata_forgets {
        let moved = m.rename(ctx(0, 0), sub, name(c"tool"), plain, name(c"x"), 0);
        assert_eq!(errno(moved), Err(libc::EXDEV));
    }
    drop(m);
    run(&["umount", to]);
    run(&["umount", from]);
    let _ = std::fs::remove_dir_all(&base);
}

#[test]
fn volumes_keep_the_flags_of_their_mounts() {
    check_flags("", false);
    check_flags("passthrough", true);
}

/// Run with --release --ignored --nocapture.
#[test]
#[ignore]
fn cost() {
    for (user, uid) in [("root", 0), ("user", JOB)] {
        let (_share, m) = setup(&format!("cost-{user}"), "", uid);
        let home = look(&m, ROOT_ID, "c0ffee-1-home").unwrap();
        let mine = look(&m, home, "mine").unwrap();
        let time = |what: &str, f: &dyn Fn()| {
            let mut runs: Vec<_> = (0..15)
                .map(|_| {
                    let start = Instant::now();
                    (0..20_000).for_each(|_| f());
                    start.elapsed().as_nanos() / 20_000
                })
                .collect();
            runs.sort();
            println!("{user} {what}: {} ns", runs[7]);
        };
        time("getattr", &|| {
            m.getattr(ctx(JOB, JOB), mine, None).unwrap();
        });
        time("lookup", &|| {
            look(&m, home, "mine").unwrap();
            m.forget(ctx(0, 0), mine, 1);
        });
        time("open and close", &|| {
            let (fh, _) = m.open(ctx(JOB, JOB), mine, false, 0).unwrap();
            m.release(ctx(JOB, JOB), mine, 0, fh.unwrap(), false, false, None).unwrap();
        });
        time("create and delete", &|| {
            let flags = (libc::O_CREAT | libc::O_RDWR) as u32;
            let (e, fh, _) =
                m.create(ctx(JOB, JOB), home, name(c"t"), 0o644, false, flags, 0, Extensions::default()).unwrap();
            m.unlink(ctx(JOB, JOB), home, name(c"t")).unwrap();
            m.release(ctx(JOB, JOB), e.inode, 0, fh.unwrap(), false, false, None).unwrap();
            m.forget(ctx(JOB, JOB), e.inode, 1);
        });
    }
}
