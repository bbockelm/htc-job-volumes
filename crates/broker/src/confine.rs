//! Give up everything the broker does not need once it has the key.
//!
//! Every supported system has what this relies on, except Landlock: it is an
//! extra that older kernels offer in part or not at all.

use landlock::{
    path_beneath_rules, Access, AccessFs, BitFlags, Ruleset, RulesetAttr, RulesetCreatedAttr, RulesetError,
    RulesetStatus, Scope, ABI,
};
use libseccomp_sys::*;
use std::ffi::CString;
use std::io::{Error, Result};

fn check(ret: libc::c_int) -> Result<()> {
    if ret < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(())
    }
}

/// Must run while the process has a single thread. `conf` stays readable.
pub fn drop_privileges(uid: u32, gid: u32, conf: &str) -> Result<()> {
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
    match limit_files(conf) {
        Ok(RulesetStatus::NotEnforced) => eprintln!("cephfs-broker: continuing without Landlock: not available"),
        Ok(_) => {}
        Err(e) => eprintln!("cephfs-broker: continuing without Landlock: {e}"),
    }
    limit_syscalls()
}

/// Where libraries, their settings, and facts about the machine are.
const READABLE: [&str; 8] = ["/usr", "/lib", "/lib64", "/etc", "/proc", "/sys", "/dev", "/run"];

/// Allow reading a few directories and changing nothing. Files that are already
/// open, sockets, and shared memory are not affected.
fn limit_files(conf: &str) -> std::result::Result<RulesetStatus, RulesetError> {
    let abi = ABI::V6;
    let read: BitFlags<AccessFs> = AccessFs::ReadFile | AccessFs::ReadDir;
    let status = Ruleset::default()
        .handle_access(AccessFs::from_all(abi))?
        // No signals or abstract sockets to processes outside.
        .scope(Scope::from_all(abi))?
        .create()?
        .add_rules(path_beneath_rules(READABLE.iter().chain([&conf]), read))?
        .restrict_self()?;
    Ok(status.ruleset)
}

/// What libcephfs and the libraries below it use, with room for other versions
/// of them. Anything else fails with ENOSYS, which libraries expect from older
/// kernels. Notably missing: starting programs, changing files by name, and
/// everything that acts on another process.
const ALLOWED: &[&str] = &[
    // memory
    "brk", "get_mempolicy", "madvise", "mbind", "membarrier", "memfd_create", "mincore", "mlock", "mlock2", "mmap",
    "mprotect", "mremap", "mseal", "msync", "munlock", "munmap", "set_mempolicy",
    // threads and signals; clone and tgkill are below
    "arch_prctl", "exit", "exit_group", "futex", "futex_waitv", "get_robust_list", "gettid", "prctl", "restart_syscall",
    "riscv_flush_icache", "riscv_hwprobe", "rseq", "rt_sigaction", "rt_sigpending", "rt_sigprocmask", "rt_sigreturn",
    "rt_sigsuspend", "rt_sigtimedwait", "sched_getaffinity", "sched_getparam", "sched_getscheduler",
    "sched_get_priority_max", "sched_get_priority_min", "sched_yield", "set_robust_list", "set_tid_address",
    "sigaltstack", "signalfd4",
    // time
    "clock_getres", "clock_gettime", "clock_nanosleep", "gettimeofday", "nanosleep", "time", "timerfd_create",
    "timerfd_gettime", "timerfd_settime", "times",
    // about this process and machine
    "getcpu", "getcwd", "getegid", "geteuid", "getgid", "getgroups", "getpgid", "getpgrp", "getpid", "getppid",
    "getpriority", "getrandom", "getresgid", "getresuid", "getrlimit", "getrusage", "getsid", "getuid", "sysinfo",
    "umask", "uname",
    // files
    "access", "close", "close_range", "dup", "dup2", "dup3", "faccessat", "faccessat2", "fadvise64", "fallocate",
    "fcntl", "fdatasync", "flock", "fstat", "fstatfs", "fsync", "ftruncate", "getdents", "getdents64", "ioctl",
    "lseek", "lstat", "newfstatat", "open", "openat", "openat2", "pread64", "preadv", "preadv2", "pwrite64",
    "pwritev", "pwritev2", "read", "readahead", "readlink", "readlinkat", "readv", "sendfile", "splice", "stat",
    "statfs", "statx", "tee", "vmsplice", "write", "writev",
    // waiting
    "epoll_create", "epoll_create1", "epoll_ctl", "epoll_pwait", "epoll_pwait2", "epoll_wait", "eventfd", "eventfd2",
    "inotify_add_watch", "inotify_init1", "inotify_rm_watch", "pause", "pipe", "pipe2", "poll", "ppoll", "pselect6",
    "select",
    // sockets; socket is below
    "accept", "accept4", "bind", "connect", "getpeername", "getsockname", "getsockopt", "listen", "recvfrom",
    "recvmmsg", "recvmsg", "sendmmsg", "sendmsg", "sendto", "setsockopt", "shutdown", "socketpair",
];

const NAMESPACES: libc::c_int = libc::CLONE_NEWNS
    | libc::CLONE_NEWCGROUP
    | libc::CLONE_NEWUTS
    | libc::CLONE_NEWIPC
    | libc::CLONE_NEWUSER
    | libc::CLONE_NEWPID
    | libc::CLONE_NEWNET;

fn limit_syscalls() -> Result<()> {
    let first = |op, a: u64, b: u64| scmp_arg_cmp { arg: 0, op, datum_a: a, datum_b: b };
    let is = |value: u64| first(scmp_compare::SCMP_CMP_EQ, value, 0);
    let me = is(unsafe { libc::getpid() } as u64);
    // Threads only. clone3 hides its flags, so it is refused, and the C library
    // then uses clone.
    let thread = (NAMESPACES | libc::CLONE_THREAD) as u64;
    let thread = first(scmp_compare::SCMP_CMP_MASKED_EQ, thread, libc::CLONE_THREAD as u64);
    let mut conditional = vec![
        ("clone", thread),
        // Aborting needs a signal to itself. Every broker on the host runs as
        // the same user, so none may signal or limit another.
        ("kill", me),
        ("tgkill", me),
        ("prlimit64", is(0)),
        ("prlimit64", me),
    ];
    for family in [libc::AF_UNIX, libc::AF_INET, libc::AF_INET6, libc::AF_NETLINK] {
        conditional.push(("socket", is(family as u64)));
    }
    let number = |name: &str| {
        let name = CString::new(name).unwrap();
        unsafe { seccomp_syscall_resolve_name(name.as_ptr()) }
    };
    unsafe {
        let ctx = seccomp_init(SCMP_ACT_ERRNO(libc::ENOSYS as u16));
        if ctx.is_null() {
            return Err(Error::other("seccomp_init failed"));
        }
        let mut ret = 0;
        // Negative numbers: calls that this machine or library does not know.
        for call in ALLOWED.iter().map(|name| number(name)).filter(|n| *n >= 0) {
            if ret == 0 {
                ret = seccomp_rule_add_array(ctx, SCMP_ACT_ALLOW, call, 0, std::ptr::null());
            }
        }
        for (name, condition) in &conditional {
            if ret == 0 {
                ret = seccomp_rule_add_array(ctx, SCMP_ACT_ALLOW, number(name), 1, condition);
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
    use super::*;
    use std::fs;

    /// Run `f` in a child, since there is no way back from a sandbox.
    fn confined(f: impl FnOnce() -> bool) {
        unsafe {
            let child = libc::fork();
            if child == 0 {
                libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0);
                libc::_exit(if f() { 0 } else { 1 });
            }
            let mut status = 0;
            assert_eq!(libc::waitpid(child, &mut status, 0), child);
            assert_eq!(status, 0);
        }
    }

    #[test]
    fn signals_reach_only_ourselves() {
        let parent = unsafe { libc::getpid() };
        confined(|| unsafe {
            limit_syscalls().is_ok()
                && libc::kill(libc::getpid(), 0) == 0
                && libc::kill(parent, 0) == -1
                && libc::kill(-1, 0) == -1
                && libc::syscall(libc::SYS_tkill, parent, 0) == -1
        });
    }

    #[test]
    fn only_expected_system_calls_work() {
        confined(|| unsafe {
            let socket = |family| libc::socket(family, libc::SOCK_DGRAM | libc::SOCK_CLOEXEC, 0);
            limit_syscalls().is_ok()
                && std::thread::spawn(|| 7).join().is_ok_and(|n| n == 7)
                && fs::read("/etc/passwd").is_ok()
                && socket(libc::AF_INET) >= 0
                && socket(libc::AF_UNIX) >= 0
                && socket(libc::AF_VSOCK) == -1
                && Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
                && libc::fork() == -1
                && libc::unshare(libc::CLONE_NEWUSER) == -1
                && std::process::Command::new("/bin/true").status().is_err()
                && fs::create_dir("/tmp/confined").is_err()
                && Error::last_os_error().raw_os_error() == Some(libc::ENOSYS)
        });
    }

    #[test]
    fn files_are_readable_in_few_places() {
        let own = std::env::temp_dir().join(format!("confine-{}", std::process::id()));
        fs::write(&own, "x").unwrap();
        let conf = own.with_extension("conf");
        fs::write(&conf, "x").unwrap();
        confined(|| match limit_files(conf.to_str().unwrap()) {
            Ok(RulesetStatus::NotEnforced) => {
                eprintln!("no Landlock here");
                true
            }
            Ok(_) => {
                fs::read("/etc/passwd").is_ok()
                    && fs::read_dir("/usr").is_ok()
                    && fs::read(&conf).is_ok()
                    && fs::write(&conf, "y").is_err()
                    && fs::read(&own).is_err()
                    && fs::remove_file(&own).is_err()
                    && fs::write(own.with_extension("new"), "x").is_err()
            }
            Err(_) => false,
        });
        fs::remove_file(own).unwrap();
        fs::remove_file(conf).unwrap();
    }
}
