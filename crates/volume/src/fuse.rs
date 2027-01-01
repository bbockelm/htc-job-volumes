//! Mounts CephFS on this host for a broker, which may not do so itself.

use crate::Fallible;
use cephfs_proto::{sock, SOCKET_NAME, VERSION};
use std::ffi::{CString, OsStr};
use std::fs::{self, OpenOptions};
use std::io;
use std::os::fd::AsRawFd;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::OpenOptionsExt;
use std::path::Path;
use std::sync::mpsc;
use std::thread;
use std::time::Duration;

/// A mount is always nosuid and nodev.
pub struct Flags {
    pub read_only: bool,
    pub noexec: bool,
}

fn c(text: &OsStr) -> Fallible<CString> {
    CString::new(text.as_bytes()).map_err(|e| e.to_string())
}

/// Mount `mnt`, and hand it to the broker that listens in `placeholder`.
pub fn mount(name: &str, mnt: &Path, placeholder: &Path, flags: Flags) -> Fallible<()> {
    let fail = |what: &str| {
        let what = what.to_string();
        move |e: io::Error| format!("{what}: {e}")
    };
    let broker = sock::connect(placeholder.join(SOCKET_NAME).as_os_str().as_bytes())
        .map_err(fail("cannot connect to the broker"))?;
    let device = OpenOptions::new()
        .read(true)
        .write(true)
        .custom_flags(libc::O_CLOEXEC)
        .open("/dev/fuse")
        .map_err(fail("/dev/fuse"))?;
    // Anyone may use the mount who can get to it: only root, and whoever root
    // shares it with. The broker serves no one but root and the job's user.
    let options = format!(
        "fd={},rootmode=40000,user_id=0,group_id=0,allow_other,default_permissions",
        device.as_raw_fd()
    );
    let mut bits = libc::MS_NOSUID | libc::MS_NODEV;
    for (set, bit) in [(flags.read_only, libc::MS_RDONLY), (flags.noexec, libc::MS_NOEXEC)] {
        if set {
            bits |= bit;
        }
    }
    let (source, target) = (c(format!("cephfs-volume-{name}").as_ref())?, c(mnt.as_os_str())?);
    let options = c(options.as_ref())?;
    let ret = unsafe {
        libc::mount(source.as_ptr(), target.as_ptr(), c"fuse.cephfs-broker".as_ptr(), bits, options.as_ptr().cast())
    };
    if ret < 0 {
        return Err(fail("cannot mount a FUSE filesystem")(io::Error::last_os_error()));
    }
    sock::send(&broker, &VERSION, &[device.as_raw_fd()]).map_err(fail("cannot hand over the mount"))?;
    // If the broker had not the only one, its end would not end the mount.
    drop(device);
    let path = mnt.to_path_buf();
    within(Duration::from_secs(20), move || fs::read_dir(path).map(drop))
        .ok_or("the broker does not answer")?
        .map_err(fail("the broker does not serve the mount"))
}

/// Unmount `mnt`, if it is mounted. This writes back what programs changed in
/// mapped files, so it can take as long as Ceph does.
pub fn unmount(mnt: &Path, patience: Duration) -> Fallible<()> {
    let target = c(mnt.as_os_str())?;
    let work = move || loop {
        // Lazily: whoever still uses it must not keep it in place.
        if unsafe { libc::umount2(target.as_ptr(), libc::MNT_DETACH | libc::UMOUNT_NOFOLLOW) } < 0 {
            let e = io::Error::last_os_error();
            return match e.raw_os_error() {
                // Not a mount, or not there.
                Some(libc::EINVAL | libc::ENOENT) => Ok(()),
                _ => Err(format!("cannot unmount: {e}")),
            };
        }
    };
    within(patience, work).unwrap_or_else(|| Err(format!("its data was not written within {} seconds", patience.as_secs())))
}

/// Do something that may hang, and leave it behind if it does.
fn within<T: Send + 'static>(time: Duration, work: impl FnOnce() -> T + Send + 'static) -> Option<T> {
    let (done, result) = mpsc::channel();
    thread::spawn(move || {
        let _ = done.send(work());
    });
    result.recv_timeout(time).ok()
}
