//! Run as root of a user namespace instead of as the host's root.
//!
//! IDs keep their meaning, so files look the same from inside. What goes away
//! is power over the host: loading modules, making devices, changing the clock.

use std::io::{Error, ErrorKind, Read, Result, Write};
use std::{fs, ptr};
use virtiofsd::oslib;

fn check(ret: libc::c_int) -> Result<libc::c_int> {
    if ret < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(ret)
    }
}

/// Run `f` in a child process and report its error number.
///
/// Must be called while the process has a single thread.
fn in_child(f: impl FnOnce() -> Result<()>) -> Result<()> {
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        let code = f().map_or_else(|e| e.raw_os_error().unwrap_or(libc::EIO), |()| 0);
        unsafe { libc::_exit(code) };
    }
    let mut status = 0;
    check(unsafe { libc::waitpid(pid, &mut status, 0) })?;
    match (libc::WIFEXITED(status), libc::WEXITSTATUS(status)) {
        (true, 0) => Ok(()),
        (true, code) => Err(Error::from_raw_os_error(code)),
        _ => Err(ErrorKind::Other.into()),
    }
}

/// Move this process into a new user namespace with the same IDs.
pub fn enter() -> Result<()> {
    let me = unsafe { libc::getpid() };
    let (mut entered, mut has_entered) = oslib::pipe()?;
    let pid = check(unsafe { libc::fork() })?;
    if pid == 0 {
        // Only a process outside the namespace may map every ID.
        drop(has_entered);
        let map = |file: &str| fs::write(format!("/proc/{me}/{file}"), "0 0 4294967295");
        let done = entered.read_exact(&mut [0]).and_then(|()| map("uid_map")).and_then(|()| map("gid_map"));
        let code = done.map_or_else(|e| e.raw_os_error().unwrap_or(libc::EIO), |()| 0);
        unsafe { libc::_exit(code) };
    }
    drop(entered);
    let unshared = check(unsafe { libc::unshare(libc::CLONE_NEWUSER) });
    if unshared.is_ok() {
        has_entered.write_all(&[0])?;
    }
    drop(has_entered);
    let mut status = 0;
    check(unsafe { libc::waitpid(pid, &mut status, 0) })?;
    unshared?;
    match libc::WEXITSTATUS(status) {
        0 if libc::WIFEXITED(status) => Ok(()),
        code => Err(Error::from_raw_os_error(code)),
    }
}

/// Find out, in a process of its own, whether the sandbox could be set up from
/// inside a user namespace. Hosts can forbid that in several ways.
pub fn probe() -> Result<()> {
    in_child(|| {
        enter()?;
        check(unsafe { libc::unshare(libc::CLONE_NEWPID | libc::CLONE_NEWNS | libc::CLONE_NEWNET) })?;
        // The first process of the new PID namespace can mount its /proc.
        in_child(|| {
            let slave = libc::MS_SLAVE | libc::MS_REC;
            check(unsafe { libc::mount(ptr::null(), c"/".as_ptr(), ptr::null(), slave, ptr::null()) })?;
            let (proc, flags) = (c"proc".as_ptr(), libc::MS_NODEV | libc::MS_NOEXEC | libc::MS_NOSUID);
            check(unsafe { libc::mount(proc, c"/proc".as_ptr(), proc, flags, ptr::null()) }).map(drop)
        })
    })
}
