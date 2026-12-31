//! The guest must never get hold of a placeholder directory itself. No broker
//! runs here, so looking one up has to fail. Needs the privileges of dev/run.

#![allow(dead_code)]

#[path = "../src/ids.rs"]
mod ids;
#[path = "../src/job.rs"]
mod job;
#[path = "../src/mux.rs"]
mod mux;

use cephfs_proto::{sock, SOCKET_NAME};
use std::ffi::CStr;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::SeqCst};
use virtiofsd::filename::{FileName, LookupName};
use virtiofsd::filesystem::*;
use virtiofsd::passthrough::{Config, PassthroughFs};

type Mux = mux::Mux<PassthroughFs>;

struct Share(PathBuf);

impl Drop for Share {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn placeholder(dir: &Path) {
    std::fs::create_dir_all(dir).unwrap();
    std::fs::set_permissions(dir, PermissionsExt::from_mode(0o755)).unwrap();
    let path = dir.join(SOCKET_NAME);
    let fd = sock::seqpacket().unwrap();
    let (addr, len) = sock::address(path.as_os_str().as_bytes()).unwrap();
    let addr = (&addr as *const libc::sockaddr_un).cast();
    assert_eq!(unsafe { libc::bind(fd.as_raw_fd(), addr, len) }, 0);
}

fn setup(name: &str) -> (Share, Mux) {
    let root = PathBuf::from(format!("/tmp/mux-test-{}-{name}", std::process::id()));
    placeholder(&root.join("vol"));
    placeholder(&root.join("deep/vol"));
    std::fs::create_dir_all(root.join("deep/plain/vol")).unwrap();
    std::fs::write(root.join("probe"), "").unwrap();
    let root_dir = root.to_str().unwrap().to_string();
    let cfg = Config { root_dir, guest_fd_limit: 10_000, announce_submounts: true, ..Default::default() };
    let m = mux::Mux::new(PassthroughFs::new(cfg).unwrap(), None, root.clone(), false, true, false, no_ids());
    m.init(FsOptions::all()).unwrap();
    (Share(root), m)
}

fn no_ids() -> ids::Ids {
    ids::Ids::new((None, None), vec![], vec![]).unwrap()
}

fn ctx() -> Context {
    Context { uid: 0.into(), gid: 0.into(), pid: 1 }
}

fn look(m: &Mux, parent: u64, name: &CStr) -> Result<u64, i32> {
    let name = LookupName::try_new(parent, name.to_bytes_with_nul()).unwrap();
    m.lookup(ctx(), parent, name).map(|e| e.inode).map_err(|e| e.raw_os_error().unwrap())
}

fn file(name: &CStr) -> FileName<'_> {
    FileName::try_from(name.to_bytes_with_nul()).unwrap()
}

#[test]
fn placeholders_stay_hidden() {
    let (_share, m) = setup("hidden");
    assert_eq!(look(&m, ROOT_ID, c"vol"), Err(libc::EIO));
    let deep = look(&m, ROOT_ID, c"deep").unwrap();
    assert_eq!(look(&m, deep, c"vol"), Err(libc::EIO));
    let plain = look(&m, deep, c"plain").unwrap();
    look(&m, plain, c"vol").unwrap();

    // Ways to hold on to a directory that is no longer kept track of.
    assert_eq!(look(&m, deep, c"."), Err(libc::ESTALE));
    assert_eq!(look(&m, plain, c".."), Err(libc::ESTALE));
    look(&m, ROOT_ID, c"deep").unwrap();
    m.forget(ctx(), deep, 1);
    assert_eq!(look(&m, deep, c"vol"), Err(libc::EIO));
    m.forget(ctx(), deep, 1);
    assert!(look(&m, deep, c"vol").is_err());

    // Directories the guest makes are kept track of too.
    let new = m.mkdir(ctx(), ROOT_ID, file(c"new"), 0o755, 0, Extensions::default()).unwrap().inode;
    placeholder(&_share.0.join("new/vol"));
    assert_eq!(look(&m, new, c"vol"), Err(libc::EIO));
    let moved = m.rename(ctx(), ROOT_ID, file(c"new"), ROOT_ID, file(c"newer"), 0);
    assert_eq!(moved.unwrap_err().raw_os_error(), Some(libc::EXDEV));

    m.init(FsOptions::all()).unwrap();
    let deep = look(&m, ROOT_ID, c"deep").unwrap();
    assert_eq!(look(&m, deep, c"vol"), Err(libc::EIO));
}

/// The guest kernel resolves links and "..". A hostile one can only ask the
/// router to, which must not do it on the host.
#[test]
fn links_lead_nowhere_on_the_host() {
    let (share, m) = setup("links");
    let outside = share.0.with_extension("outside");
    std::fs::create_dir_all(outside.join("dir")).unwrap();
    std::fs::write(outside.join("file"), "host").unwrap();
    let _outside = Share(outside.clone());
    let up = Path::new("..").join(outside.file_name().unwrap());
    for (i, target) in [outside.join("file"), up.join("file"), outside.join("dir"), up.join("dir")].iter().enumerate() {
        let name = std::ffi::CString::new(format!("link{i}")).unwrap();
        std::os::unix::fs::symlink(target, share.0.join(format!("link{i}"))).unwrap();
        let link = look(&m, ROOT_ID, &name).unwrap();
        assert_eq!(m.readlink(ctx(), link).unwrap(), target.as_os_str().as_bytes());
        for flags in [libc::O_RDONLY, libc::O_WRONLY | libc::O_TRUNC, libc::O_DIRECTORY] {
            assert!(m.open(ctx(), link, false, flags as u32).is_err(), "{target:?}");
        }
        assert!(m.opendir(ctx(), link, 0).is_err(), "{target:?}");
        assert_eq!(look(&m, link, c"file"), Err(libc::ENOTDIR));
        let new = m.mkdir(ctx(), link, file(c"new"), 0o755, 0, Extensions::default());
        assert!(new.is_err(), "{target:?}");
    }
    // Above the root is the root.
    assert_eq!(look(&m, ROOT_ID, c"..").unwrap(), look(&m, ROOT_ID, c".").unwrap());
    for name in [c"../x", c"a/b", c"/etc"] {
        assert!(LookupName::try_new(ROOT_ID, name.to_bytes_with_nul()).is_err(), "{name:?}");
        assert!(FileName::try_from(name.to_bytes_with_nul()).is_err(), "{name:?}");
    }
    assert!(FileName::try_from(c"..".to_bytes_with_nul()).is_err());
    assert_eq!(std::fs::read(outside.join("file")).unwrap(), b"host");
    assert!(!outside.join("dir/new").exists());
}

/// Ids are easy to predict, so another thread may use one before it is given out.
#[test]
fn guessed_ids_lead_nowhere() {
    let (_share, m) = setup("guess");
    let next = AtomicU64::new(look(&m, ROOT_ID, c"probe").unwrap() + 1);
    let (won, stop) = (AtomicBool::new(false), AtomicBool::new(false));
    std::thread::scope(|s| {
        for _ in 0..4 {
            s.spawn(|| {
                while !stop.load(SeqCst) {
                    let guess = next.load(SeqCst);
                    let found = look(&m, guess, c"vol");
                    if found.is_ok() {
                        won.store(true, SeqCst);
                    }
                }
            });
        }
        for _ in 0..4_000 {
            assert_eq!(look(&m, ROOT_ID, c"vol"), Err(libc::EIO));
            let deep = look(&m, ROOT_ID, c"deep").unwrap();
            next.store(deep + 1, SeqCst);
            m.forget(ctx(), deep, 1);
        }
        stop.store(true, SeqCst);
    });
    assert!(!won.load(SeqCst), "reached a placeholder");
}
