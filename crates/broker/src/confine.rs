//! Give up everything the broker does not need once it has the key.

use libseccomp_sys::*;
use std::io::{Error, Result};

fn check(ret: libc::c_int) -> Result<()> {
    if ret < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Must run while the process has a single thread.
pub fn drop_privileges(uid: u32, gid: u32) -> Result<()> {
    unsafe {
        if libc::geteuid() == 0 {
            check(libc::setgroups(0, std::ptr::null()))?;
            check(libc::setresgid(gid, gid, gid))?;
            // Leaving uid 0 also clears every capability.
            check(libc::setresuid(uid, uid, uid))?;
        } else if libc::geteuid() != uid || libc::getegid() != gid {
            return Err(Error::from_raw_os_error(libc::EPERM));
        }
        // No core dumps, no ptrace, no /proc/<pid>/mem: the key is in memory.
        let none = libc::rlimit { rlim_cur: 0, rlim_max: 0 };
        check(libc::setrlimit(libc::RLIMIT_CORE, &none))?;
        check(libc::prctl(libc::PR_SET_DUMPABLE, 0, 0, 0, 0))?;
        check(libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0))?;
        check(libc::chdir(c"/".as_ptr()))?;
    }
    deny_syscalls()
}

/// libcephfs needs too much for an allow list to be stable across versions, so
/// this denies what would help an attacker leave the process.
fn deny_syscalls() -> Result<()> {
    let denied = [
        libc::SYS_execve,
        libc::SYS_execveat,
        libc::SYS_ptrace,
        libc::SYS_process_vm_readv,
        libc::SYS_process_vm_writev,
        libc::SYS_pidfd_getfd,
        libc::SYS_pidfd_send_signal,
        libc::SYS_tkill,
        libc::SYS_mount,
        libc::SYS_umount2,
        libc::SYS_pivot_root,
        libc::SYS_chroot,
        libc::SYS_unshare,
        libc::SYS_setns,
        libc::SYS_bpf,
        libc::SYS_perf_event_open,
        libc::SYS_userfaultfd,
        libc::SYS_io_uring_setup,
        libc::SYS_keyctl,
        libc::SYS_add_key,
        libc::SYS_request_key,
        libc::SYS_open_by_handle_at,
        libc::SYS_init_module,
        libc::SYS_finit_module,
        libc::SYS_kexec_load,
    ];
    unsafe {
        let ctx = seccomp_init(SCMP_ACT_ALLOW);
        if ctx.is_null() {
            return Err(Error::other("seccomp_init failed"));
        }
        let mut ret = 0;
        for call in denied {
            if ret == 0 {
                ret = seccomp_rule_add(ctx, SCMP_ACT_ERRNO(libc::EPERM as u16), call as i32, 0);
            }
        }
        // Every broker on the host runs as the same user, so none may signal
        // another. Aborting still needs a signal to itself.
        let other = scmp_arg_cmp {
            arg: 0,
            op: scmp_compare::SCMP_CMP_NE,
            datum_a: libc::getpid() as u64,
            datum_b: 0,
        };
        for call in [libc::SYS_kill, libc::SYS_tgkill, libc::SYS_rt_sigqueueinfo, libc::SYS_rt_tgsigqueueinfo] {
            if ret == 0 {
                ret = seccomp_rule_add_array(ctx, SCMP_ACT_ERRNO(libc::EPERM as u16), call as i32, 1, &other);
            }
        }
        if ret == 0 {
            ret = seccomp_load(ctx);
        }
        seccomp_release(ctx);
        if ret < 0 {
            return Err(Error::from_raw_os_error(-ret));
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    #[test]
    fn signals_reach_only_ourselves() {
        unsafe {
            let parent = libc::getpid();
            let child = libc::fork();
            if child == 0 {
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                let ok = super::deny_syscalls().is_ok()
                    && libc::kill(libc::getpid(), 0) == 0
                    && libc::kill(parent, 0) == -1
                    && libc::kill(-1, 0) == -1
                    && libc::syscall(libc::SYS_tkill, parent, 0) == -1;
                libc::_exit(if ok { 0 } else { 1 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
            assert_eq!(status, 0);
        }
    }
}
