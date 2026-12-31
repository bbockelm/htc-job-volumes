//! Have HTCondor run a job again when CephFS failed under it.
//!
//! When a job exits, the starter looks in its scratch directory for a file that
//! says its wrapper failed. If it is there, the starter drops the results and
//! puts the job back in the queue, whatever its exit code.

use crate::Fallible;
use serde_json::Value;
use std::ffi::CString;
use std::fs::File;
use std::io::{self, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{fchown, MetadataExt};
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::time::Duration;

const FAILURE: &str = ".job_wrapper_failure";
/// The starter writes this into each scratch directory.
const JOB_AD: &str = ".job.ad";
const DOCKER_TIMEOUT: Duration = Duration::from_secs(10);

/// Find the scratch directory of the job whose container uses a volume.
///
/// Docker holds a lock on that container while it waits for us, and answers
/// questions about it only in lists.
pub fn scratch(docker: &Path, volume: &str) -> Fallible<PathBuf> {
    let list = containers(docker, volume).map_err(|e| format!("cannot ask {}: {e}", docker.display()))?;
    find_scratch(&list, volume, |dir| dir.join(JOB_AD).is_file())
        .ok_or_else(|| format!("option htcondor: volume {volume} is not used by an HTCondor job"))
}

fn containers(docker: &Path, volume: &str) -> io::Result<Value> {
    let mut stream = UnixStream::connect(docker)?;
    stream.set_read_timeout(Some(DOCKER_TIMEOUT))?;
    stream.set_write_timeout(Some(DOCKER_TIMEOUT))?;
    // Volume names need no escaping. HTTP/1.0 keeps the reply in one piece.
    let filter = format!("%7B%22volume%22%3A%5B%22{volume}%22%5D%7D");
    write!(stream, "GET /containers/json?all=1&filters={filter} HTTP/1.0\r\nHost: docker\r\n\r\n")?;
    let mut reply = String::new();
    stream.take(16 << 20).read_to_string(&mut reply)?;
    let (head, body) = reply.split_once("\r\n\r\n").unwrap_or((&reply, ""));
    let status = head.lines().next().unwrap_or("");
    if status.split(' ').nth(1) != Some("200") {
        return Err(io::Error::other(format!("{status}: {}", body.trim())));
    }
    Ok(serde_json::from_str(body)?)
}

fn find_scratch(list: &Value, volume: &str, is_scratch: impl Fn(&Path) -> bool) -> Option<PathBuf> {
    // Newest first.
    list.as_array()?.iter().filter(|c| c["Labels"]["org.htcondorproject"] == "True").find_map(|container| {
        let mounts = container["Mounts"].as_array()?;
        if !mounts.iter().any(|m| m["Type"] == "volume" && m["Name"] == volume) {
            return None;
        }
        // Either the scratch directory itself or the directory around it.
        let binds = mounts.iter().filter(|m| m["Type"] == "bind").filter_map(|m| m["Source"].as_str());
        binds.map(Path::new).flat_map(|d| [d.to_path_buf(), d.join("scratch")]).find(|d| is_scratch(d))
    })
}

/// Leave the file, unless there is one already: a job wrapper has more to say.
///
/// The directory belongs to the job, which may have put anything there.
pub fn fail(scratch: &Path, why: &str) -> io::Result<()> {
    let open = |at: i32, path: &[u8], flags: i32| {
        let path = CString::new(path)?;
        match unsafe { libc::openat(at, path.as_ptr(), flags | libc::O_NOFOLLOW | libc::O_CLOEXEC, 0o644) } {
            fd if fd < 0 => Err(io::Error::last_os_error()),
            fd => Ok(unsafe { File::from_raw_fd(fd) }),
        }
    };
    let dir = open(libc::AT_FDCWD, scratch.as_os_str().as_bytes(), libc::O_RDONLY | libc::O_DIRECTORY)?;
    let create = || open(dir.as_raw_fd(), FAILURE.as_bytes(), libc::O_WRONLY | libc::O_CREAT | libc::O_EXCL);
    let mut file = match create() {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            let there = open(dir.as_raw_fd(), FAILURE.as_bytes(), libc::O_PATH).and_then(|f| f.metadata());
            if there.is_ok_and(|m| m.is_file()) {
                return Ok(());
            }
            // The starter may not take anything else for a failure.
            let name = CString::new(FAILURE)?;
            for flags in [0, libc::AT_REMOVEDIR] {
                unsafe { libc::unlinkat(dir.as_raw_fd(), name.as_ptr(), flags) };
            }
            create()?
        }
        other => other?,
    };
    // That it exists is what counts, so the rest may fail.
    let owner = dir.metadata()?;
    let _ = fchown(&file, Some(owner.uid()), Some(owner.gid()));
    writeln!(file, "{}", why.replace(|c: char| c.is_control(), " "))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::os::unix::fs::symlink;

    #[test]
    fn finds_the_scratch_directory() {
        let list: Value = serde_json::from_str(
            r#"[{"Labels": {}, "Mounts": [{"Type": "volume", "Name": "v"}, {"Type": "bind", "Source": "/other"}]},
                {"Labels": {"org.htcondorproject": "True"}, "Mounts": [{"Type": "bind", "Source": "/x"},
                 {"Type": "volume", "Name": "v2"}]},
                {"Labels": {"org.htcondorproject": "True"}, "Mounts": [{"Type": "bind", "Source": "/etc"},
                 {"Type": "volume", "Name": "v", "Source": "/x"}, {"Type": "bind", "Source": "/execute/dir_7"}]}]"#,
        )
        .unwrap();
        let find = |want: &str| find_scratch(&list, "v", |d| d == Path::new(want)).is_some();
        assert!(find("/execute/dir_7") && find("/execute/dir_7/scratch"));
        assert!(!find("/other") && !find("/x"));
    }

    #[test]
    fn leaves_what_is_already_there() {
        let dir = std::env::temp_dir().join(format!("htcondor-{}", std::process::id()));
        fs::create_dir(&dir).unwrap();
        let file = dir.join(FAILURE);
        fail(&dir, "one\ntwo").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one two\n");
        fail(&dir, "later").unwrap();
        assert_eq!(fs::read_to_string(&file).unwrap(), "one two\n");
        fs::remove_file(&file).unwrap();
        let outside = dir.join("outside");
        symlink(&outside, &file).unwrap();
        for _ in 0..2 {
            fail(&dir, "x").unwrap();
            assert!(!outside.exists());
            assert_eq!(fs::read_to_string(&file).unwrap(), "x\n");
            fs::remove_file(&file).unwrap();
            fs::create_dir(&file).unwrap();
        }
        fs::remove_dir(&file).unwrap();
        fs::remove_dir(&dir).unwrap();
        assert!(fail(&dir, "x").is_err());
    }
}
