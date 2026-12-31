//! Works on the container's volumes as the container's user.
//!
//! The user comes from the container's configuration on the host. What the guest
//! says about who is asking only ever selects one of that user's groups.

use cephfs_proto::MountFlags;
use serde::Deserialize;
use std::cell::Cell;
use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufReader, Error, ErrorKind, Result};
use std::marker::PhantomData;
use std::os::fd::AsRawFd;
use std::os::unix::fs::{MetadataExt, OpenOptionsExt};
use std::path::Path;

pub struct Job {
    /// The container's id. Kata names the directory of its image after it.
    pub container: String,
    pub uid: u32,
    gid: u32,
    groups: Vec<u32>,
    /// The flags that the volumes have where they come from. Kata's own mount
    /// of one loses them if it is read-only.
    sources: HashMap<(u64, u64), MountFlags>,
}

#[derive(Deserialize)]
struct Bundle {
    process: Process,
    #[serde(default)]
    mounts: Vec<Mount>,
    #[serde(default)]
    annotations: HashMap<String, String>,
}

#[derive(Deserialize)]
struct Mount {
    #[serde(default)]
    source: String,
}

#[derive(Deserialize)]
struct Process {
    user: User,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct User {
    uid: u32,
    gid: u32,
    #[serde(default)]
    additional_gids: Vec<u32>,
}

thread_local! {
    static HAS_GROUPS: Cell<bool> = const { Cell::new(false) };
}

/// Which file is at `path`, and the flags of the mount it is on.
fn mount_flags(path: &Path) -> Result<((u64, u64), MountFlags)> {
    let file = OpenOptions::new().read(true).custom_flags(libc::O_PATH | libc::O_CLOEXEC).open(path)?;
    let meta = file.metadata()?;
    let mut fs: libc::statvfs = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstatvfs(file.as_raw_fd(), &mut fs) } < 0 {
        return Err(Error::last_os_error());
    }
    let has = |flag| fs.f_flag & flag != 0;
    let flags =
        MountFlags { nosuid: has(libc::ST_NOSUID), nodev: has(libc::ST_NODEV), noexec: has(libc::ST_NOEXEC) };
    Ok(((meta.dev(), meta.ino()), flags))
}

/// Lasts until dropped, on the thread that made it.
pub struct Switched(PhantomData<*const ()>);

fn set_groups(groups: &[u32]) -> Result<()> {
    if HAS_GROUPS.get() {
        return Ok(());
    }
    // The C library's function would change every thread.
    match unsafe { libc::syscall(libc::SYS_setgroups, groups.len(), groups.as_ptr()) } {
        0 => HAS_GROUPS.set(true),
        _ => return Err(Error::last_os_error()),
    }
    Ok(())
}

/// To be called when something else may have changed this thread's groups.
pub fn forget_groups() {
    HAS_GROUPS.set(false);
}

fn set_fs_id(call: libc::c_long, id: u32) -> Result<()> {
    // This returns the previous id whether it worked or not. An invalid id
    // changes nothing.
    unsafe { libc::syscall(call, id) };
    if unsafe { libc::syscall(call, u32::MAX) } as u32 == id {
        Ok(())
    } else {
        Err(Error::from_raw_os_error(libc::EPERM))
    }
}

impl Job {
    /// Read the configuration of the container that this process serves. Kata
    /// starts it in the directory that has it. `None` if the container runs as
    /// root, or shares its VM with others.
    pub fn find(bundle: &Path) -> Result<Option<Job>> {
        let file = BufReader::new(File::open(bundle.join("config.json"))?);
        let Bundle { process: Process { user }, mounts, annotations } = serde_json::from_reader(file)?;
        let container = bundle.canonicalize()?.file_name().and_then(|n| n.to_str()).map(str::to_owned);
        let container = container.ok_or(ErrorKind::InvalidInput)?;
        let pod = annotations.keys().any(|k| k.starts_with("io.kubernetes.cri"));
        if pod || user.uid == 0 {
            return Ok(None);
        }
        // Those without a path are not from the host.
        let sources = mounts.iter().map(|m| Path::new(&m.source)).filter(|p| p.is_absolute());
        let sources = sources.filter_map(|p| mount_flags(p).ok()).collect();
        Ok(Some(Job { container, uid: user.uid, gid: user.gid, groups: user.additional_gids, sources }))
    }

    /// The flags that the host mounted a volume with.
    pub fn flags(&self, volume: &Path) -> MountFlags {
        let Ok((file, here)) = mount_flags(volume) else {
            return MountFlags { nosuid: true, nodev: true, noexec: false };
        };
        let there = self.sources.get(&file).copied().unwrap_or_default();
        MountFlags {
            nosuid: here.nosuid || there.nosuid,
            nodev: here.nodev || there.nodev,
            noexec: here.noexec || there.noexec,
        }
    }

    /// Give this thread the job's rights to files, and none of root's.
    pub fn switch(&self, wanted_gid: u32) -> Result<Switched> {
        // As newgrp allows.
        let gid = if self.groups.contains(&wanted_gid) { wanted_gid } else { self.gid };
        let switched = Switched(PhantomData);
        set_groups(&self.groups)?;
        set_fs_id(libc::SYS_setfsgid, gid)?;
        // The kernel takes away the capabilities that concern files as well.
        set_fs_id(libc::SYS_setfsuid, self.uid)?;
        Ok(switched)
    }
}

impl Drop for Switched {
    fn drop(&mut self) {
        // The groups stay: they add nothing to what root can do, and changing
        // them every time would double the cost.
        let back = set_fs_id(libc::SYS_setfsuid, 0).and_then(|()| set_fs_id(libc::SYS_setfsgid, 0));
        if back.is_err() {
            // The next request on this thread would run as the wrong user.
            std::process::abort();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn find(config: &str) -> Result<Option<Job>> {
        static NEXT: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);
        let n = NEXT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("bundle-{}-{n}", std::process::id()));
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("config.json"), config)?;
        let job = Job::find(&dir);
        std::fs::remove_dir_all(&dir)?;
        job
    }

    #[test]
    fn reads_the_user() {
        let job = find(r#"{"ociVersion":"1","process":{"args":[],"user":{"uid":7,"gid":8,"additionalGids":[8,9]}}}"#);
        let job = job.unwrap().unwrap();
        assert_eq!((job.uid, job.gid, job.groups), (7, 8, vec![8, 9]));
        assert!(job.container.starts_with("bundle-"));
        assert!(find(r#"{"process":{"user":{"uid":7,"gid":8}}}"#).unwrap().unwrap().groups.is_empty());
    }

    #[test]
    fn leaves_root_and_pods_alone() {
        assert!(find(r#"{"process":{"user":{"uid":0,"gid":0}}}"#).unwrap().is_none());
        let pod = r#"{"process":{"user":{"uid":7,"gid":8}},"annotations":{"io.kubernetes.cri.container-type":"sandbox"}}"#;
        assert!(find(pod).unwrap().is_none());
    }

    #[test]
    fn needs_a_user() {
        assert!(find("{}").is_err());
        assert!(find(r#"{"process":{"user":{"gid":8}}}"#).is_err());
        assert!(Job::find(Path::new("/nonexistent")).is_err());
    }
}
