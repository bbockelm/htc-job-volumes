//! Deletes a directory tree without ever entering a mount.

use std::ffi::{CStr, CString};
use std::io::{Error, Result};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, IntoRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::path::Path;

fn check(ret: libc::c_int) -> Result<libc::c_int> {
    if ret < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Open a directory in `parent`. The kernel refuses if it is a mount of any kind
/// (EXDEV) or a symbolic link.
fn enter(parent: RawFd, name: &CStr) -> Result<OwnedFd> {
    let mut how: libc::open_how = unsafe { mem::zeroed() };
    how.flags = (libc::O_RDONLY | libc::O_DIRECTORY | libc::O_CLOEXEC) as u64;
    how.resolve = libc::RESOLVE_NO_XDEV | libc::RESOLVE_NO_SYMLINKS | libc::RESOLVE_BENEATH;
    let fd = unsafe { libc::syscall(libc::SYS_openat2, parent, name.as_ptr(), &how, mem::size_of_val(&how)) };
    Ok(unsafe { OwnedFd::from_raw_fd(check(fd as libc::c_int)?) })
}

/// The names in a directory, and which are directories themselves.
fn list(dir: &OwnedFd) -> Result<Vec<(CString, bool)>> {
    let stream = unsafe { libc::fdopendir(dir.try_clone()?.into_raw_fd()) };
    if stream.is_null() {
        return Err(Error::last_os_error());
    }
    let mut names = Vec::new();
    let result = loop {
        unsafe { *libc::__errno_location() = 0 };
        let entry = unsafe { libc::readdir(stream) };
        if entry.is_null() {
            break match Error::last_os_error() {
                e if e.raw_os_error() == Some(0) => Ok(()),
                e => Err(e),
            };
        }
        let name = unsafe { CStr::from_ptr((*entry).d_name.as_ptr()) };
        if name != c"." && name != c".." {
            // Our state is on filesystems that fill in the type.
            names.push((name.to_owned(), unsafe { (*entry).d_type } == libc::DT_DIR));
        }
    };
    unsafe { libc::closedir(stream) };
    // Directories first: if one cannot go, the files that describe it stay.
    names.sort_by_key(|(_, is_dir)| !is_dir);
    result.map(|()| names)
}

fn entry(parent: RawFd, name: &CStr, is_dir: bool) -> Result<()> {
    if is_dir {
        let dir = enter(parent, name)?;
        for (name, is_dir) in list(&dir)? {
            entry(dir.as_raw_fd(), &name, is_dir)?;
        }
    }
    // Also refused, with EBUSY, if something is mounted there.
    check(unsafe { libc::unlinkat(parent, name.as_ptr(), if is_dir { libc::AT_REMOVEDIR } else { 0 }) }).map(drop)
}

/// Delete `dir` and what is in it. Fails at the first mount.
pub fn tree(dir: &Path) -> Result<()> {
    let (Some(parent), Some(name)) = (dir.parent(), dir.file_name()) else {
        return Err(Error::from_raw_os_error(libc::EINVAL));
    };
    let parent = std::fs::File::open(parent)?;
    entry(parent.as_raw_fd(), &CString::new(name.as_bytes())?, true)
}

#[cfg(test)]
mod tests {
    use super::tree;
    use std::fs;

    #[test]
    fn deletes_a_tree_but_not_what_links_lead_to() {
        let top = std::env::temp_dir().join(format!("delete-{}", std::process::id()));
        fs::create_dir_all(top.join("volume/a/b")).unwrap();
        fs::create_dir(top.join("other")).unwrap();
        for file in ["volume/options", "volume/a/b/file", "other/precious"] {
            fs::write(top.join(file), "x").unwrap();
        }
        std::os::unix::fs::symlink(top.join("other"), top.join("volume/a/link")).unwrap();
        tree(&top.join("volume")).unwrap();
        assert!(!top.join("volume").exists() && top.join("other/precious").exists());
        fs::remove_dir_all(top).unwrap();
    }
}
