//! A volume is a directory: `options` holds what Docker asked for and `mnt` is
//! the broker's placeholder. `mounting` is there while Docker waits for a mount.
//! `report` is where the broker says how it went. `scratch` names the directory
//! of the HTCondor job that has to know. With the fuse option, `mnt` is where
//! CephFS itself is mounted, and the placeholder is `broker`.
//! Its broker is a systemd unit named after it.

use crate::{config, delete, fuse, htcondor, Fallible, Opt};
use std::collections::HashMap;
use std::ffi::{CStr, CString, OsStr};
use std::fs::{self, DirBuilder};
use std::io::{self, Read};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};
use std::sync::Mutex;
use std::thread;
use std::time::{Duration, Instant};

pub struct Volumes {
    opt: Opt,
    /// Volumes being mounted or removed right now.
    busy: Mutex<Vec<String>>,
}

struct Busy<'a>(&'a Volumes, String);

impl Drop for Busy<'_> {
    fn drop(&mut self) {
        self.0.busy.lock().unwrap().retain(|n| *n != self.1);
    }
}

struct User {
    uid: u32,
    gid: u32,
    groups: Vec<u32>,
}

/// Everything the broker can do without. It also confines itself, but only once
/// it has read the key and opened its socket.
const SANDBOX: &[&str] = &[
    "DevicePolicy=closed",
    "KeyringMode=private",
    "LockPersonality=yes",
    "MemoryDenyWriteExecute=yes",
    "NoNewPrivileges=yes",
    "PrivateDevices=yes",
    "PrivateIPC=yes",
    "PrivateTmp=yes",
    "ProcSubset=pid",
    "ProtectClock=yes",
    "ProtectControlGroups=yes",
    "ProtectHostname=yes",
    "ProtectKernelLogs=yes",
    "ProtectKernelModules=yes",
    "ProtectKernelTunables=yes",
    "ProtectProc=invisible",
    "ProtectSystem=strict",
    // ProtectSystem leaves it writable when combined with some of the others.
    "ReadOnlyPaths=/run",
    "RestrictAddressFamilies=AF_UNIX AF_INET AF_INET6 AF_NETLINK",
    "RestrictNamespaces=yes",
    "RestrictRealtime=yes",
    "RestrictSUIDSGID=yes",
    "SystemCallArchitectures=native",
    "TasksMax=512",
];

/// Whether systemd's ProtectHome would hide a file.
fn in_home(path: &str) -> bool {
    ["/home/", "/root/", "/run/user/"].iter().any(|home| path.starts_with(home))
}

fn context(what: impl std::fmt::Display) -> impl Fn(io::Error) -> String {
    move |e| format!("{what}: {e}")
}

fn mkdir(path: &Path, mode: u32) -> Fallible<()> {
    DirBuilder::new().recursive(true).mode(mode).create(path).map_err(context(path.display()))
}

/// Names become file and unit names. Docker is this strict too.
fn check_name(name: &str) -> Fallible<()> {
    let plain = |c: char| c.is_ascii_alphanumeric() || "_.-".contains(c);
    if name.len() > 128 || !name.starts_with(|c: char| c.is_ascii_alphanumeric()) || !name.chars().all(plain) {
        return Err(format!("invalid volume name {name:?}"));
    }
    Ok(())
}

/// The broker refuses these too; this reports them sooner.
fn check_path(path: &str) -> Fallible<()> {
    if path.len() > 4096 || path.contains('\0') || path.split('/').any(|n| ["", ".", ".."].contains(&n)) {
        return Err(format!("option path must name a directory below the share, such as a/b, not {path:?}"));
    }
    Ok(())
}

fn check_show(show: &str) -> Fallible<()> {
    if show.split('+').any(|class| !["user", "group", "world"].contains(&class)) {
        return Err(format!("option show must be user, group, or world, or several joined by \"+\", not {show:?}"));
    }
    Ok(())
}

fn unit(name: &str) -> String {
    format!("cephfs-volume-{name}.service")
}

fn systemd(program: &str, args: &[String]) -> Fallible<Output> {
    Command::new(program).args(args).output().map_err(context(program))
}

fn systemctl(args: &[&str]) -> Fallible<Output> {
    systemd("systemctl", &args.iter().map(|s| s.to_string()).collect::<Vec<_>>())
}

fn look_up(name: &str) -> Fallible<User> {
    let c_name = CString::new(name).map_err(|_| "invalid user name".to_string())?;
    let mut buf = vec![0; 1 << 16];
    let mut pw: libc::passwd = unsafe { std::mem::zeroed() };
    let mut found = std::ptr::null_mut();
    let ret = unsafe { libc::getpwnam_r(c_name.as_ptr(), &mut pw, buf.as_mut_ptr(), buf.len(), &mut found) };
    if ret != 0 {
        return Err(format!("cannot look up user {name}: {}", io::Error::from_raw_os_error(ret)));
    }
    if found.is_null() {
        return Err(format!("there is no user {name}"));
    }
    let real_name = unsafe { CStr::from_ptr(pw.pw_name) };
    let mut count = 1024;
    let mut groups = vec![0; count as usize];
    if unsafe { libc::getgrouplist(real_name.as_ptr(), pw.pw_gid, groups.as_mut_ptr(), &mut count) } < 0 {
        return Err(format!("user {name} is in too many groups"));
    }
    groups.truncate(count as usize);
    groups.retain(|g| *g != pw.pw_gid);
    Ok(User { uid: pw.pw_uid, gid: pw.pw_gid, groups })
}

fn options(file: PathBuf) -> Fallible<HashMap<String, String>> {
    let text = fs::read(&file).map_err(context(file.display()))?;
    serde_json::from_slice(&text).map_err(|e| format!("{}: {e}", file.display()))
}

fn is_set(opts: &HashMap<String, String>, key: &str) -> bool {
    opts.get(key).is_some_and(|v| v == "true")
}

/// Errors end up in logs and in what HTCondor tells its users.
pub fn one_line(text: &str) -> String {
    const MAX: usize = 500;
    let words: Vec<_> = text.split(|c: char| c.is_whitespace() || c.is_control()).filter(|w| !w.is_empty()).collect();
    let line = words.join(" ");
    match line.char_indices().nth(MAX) {
        Some((end, _)) => format!("{}...", &line[..end]),
        None => line,
    }
}

/// The user that the router runs as: a name or a number.
fn peer(value: &str) -> Fallible<u32> {
    if value.starts_with(|c: char| c.is_ascii_digit()) {
        // The highest one stands for no user.
        return match value.parse() {
            Ok(uid) if uid != u32::MAX => Ok(uid),
            _ => Err(format!("option peer_uid must be a user or its number, not {value:?}")),
        };
    }
    Ok(look_up(value)?.uid)
}

impl Volumes {
    pub fn new(opt: Opt) -> Fallible<Volumes> {
        mkdir(&opt.state, 0o700)?;
        // Earlier versions left it open.
        fs::set_permissions(&opt.state, PermissionsExt::from_mode(0o700)).map_err(context(opt.state.display()))?;
        let volumes = Volumes { opt, busy: Mutex::new(Vec::new()) };
        for (name, mnt) in volumes.list()? {
            // Docker was told that this mount failed, and will not undo it.
            if mnt.with_file_name("mounting").exists() {
                eprintln!("removing volume {name}: its mount was interrupted");
                volumes.remove(&name).unwrap_or_else(|e| eprintln!("{e}"));
            }
        }
        Ok(volumes)
    }

    fn dir(&self, name: &str) -> Fallible<PathBuf> {
        check_name(name)?;
        Ok(self.opt.state.join(name))
    }

    fn claim(&self, name: &str) -> Fallible<Busy<'_>> {
        let mut busy = self.busy.lock().unwrap();
        if busy.iter().any(|n| n == name) {
            return Err(format!("volume {name} is busy"));
        }
        busy.push(name.to_string());
        Ok(Busy(self, name.to_string()))
    }

    pub fn create(&self, name: &str, opts: &HashMap<String, String>) -> Fallible<()> {
        let dir = self.dir(name)?;
        for key in opts.keys() {
            if !["share", "user", "path", "show", "read_only", "nosuid", "nodev", "noexec", "peer_uid", "htcondor", "report", "fuse"].contains(&key.as_str()) {
                return Err(format!("unknown option {key}"));
            }
        }
        for key in ["share", "user"] {
            if opts.get(key).is_none_or(|v| v.is_empty()) {
                return Err(format!("option {key} is required"));
            }
        }
        for key in ["read_only", "nosuid", "nodev", "noexec", "htcondor", "report", "fuse"] {
            if opts.get(key).is_some_and(|v| v != "true" && v != "false") {
                return Err(format!("option {key} must be true or false"));
            }
        }
        if is_set(opts, "htcondor") && is_set(opts, "report") {
            return Err("options htcondor and report exclude each other".into());
        }
        if let Some(path) = opts.get("path") {
            check_path(path)?;
        }
        if let Some(show) = opts.get("show") {
            check_show(show)?;
        }
        // Report mistakes now rather than when the container starts.
        config::share(&self.opt.config, &opts["share"])?;
        let user = look_up(&opts["user"])?;
        let peer = opts.get("peer_uid").map(|v| peer(v)).transpose()?;
        if is_set(opts, "fuse") && peer.is_some_and(|uid| uid != user.uid) {
            return Err("with option fuse, peer_uid can only be the volume's user".into());
        }

        let _busy = self.claim(name)?;
        if self.active(name)? {
            return Err(format!("volume {name} is in use"));
        }
        mkdir(&dir.join("mnt"), 0o755)?;
        let file = dir.join("options");
        fs::write(&file, serde_json::to_vec(opts).unwrap()).map_err(context(file.display()))
    }

    /// Where the volume is, if it exists.
    pub fn get(&self, name: &str) -> Fallible<PathBuf> {
        let dir = self.dir(name)?;
        if !dir.join("options").exists() {
            return Err(format!("no such volume: {name}"));
        }
        Ok(dir.join("mnt"))
    }

    pub fn list(&self) -> Fallible<Vec<(String, PathBuf)>> {
        let entries = fs::read_dir(&self.opt.state).map_err(context(self.opt.state.display()))?;
        let names = entries.flatten().filter_map(|e| e.file_name().into_string().ok());
        Ok(names.filter_map(|n| self.get(&n).ok().map(|p| (n, p))).collect())
    }

    fn active(&self, name: &str) -> Fallible<bool> {
        let deadline = Instant::now() + Duration::from_secs(30);
        loop {
            let out = systemctl(&["show", "--property=ActiveState", "--value", &unit(name)])?;
            match String::from_utf8_lossy(&out.stdout).trim() {
                "inactive" | "failed" => return Ok(false),
                // A job restarted from a checkpoint uses the same name again.
                "deactivating" if Instant::now() < deadline => thread::sleep(Duration::from_millis(100)),
                _ => return Ok(true),
            }
        }
    }

    /// Start the volume's broker and wait until it has mounted CephFS.
    pub fn mount(&self, name: &str) -> Fallible<PathBuf> {
        let start = Instant::now();
        let mnt = self.get(name)?;
        let _busy = self.claim(name)?;
        if self.active(name)? {
            return Err(format!("volume {name} is in use by another container"));
        }
        let mounting = mnt.with_file_name("mounting");
        fs::write(&mounting, "").map_err(context(mounting.display()))?;
        // Docker's patience also covers the wait for an earlier broker.
        let timeout = Duration::from_secs(self.opt.mount_timeout.into()).saturating_sub(start.elapsed());
        let started = self.start(name, &mnt, timeout.max(Duration::from_secs(5)));
        let started = started.and_then(|()| fs::remove_file(&mounting).map_err(context(mounting.display())));
        started.inspect_err(|_| {
            // Docker does not unmount what never mounted, so nothing else
            // would remove the volume.
            if let Some(dir) = mnt.parent() {
                if let Err(e) = self.discard(dir) {
                    eprintln!("{e}");
                }
            }
        })?;
        Ok(mnt)
    }

    /// How long an unmount may take.
    fn patience(&self) -> Duration {
        Duration::from_secs(self.opt.unmount_timeout.into())
    }

    /// Delete a volume's directory, but never anything in CephFS.
    fn discard(&self, dir: &Path) -> Fallible<()> {
        fuse::unmount(&dir.join("mnt"), self.patience())?;
        match delete::tree(dir) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => Err(context(format!("cannot delete {}", dir.display()))(e)),
            _ => Ok(()),
        }
    }

    fn start(&self, name: &str, mnt: &Path, timeout: Duration) -> Fallible<()> {
        let opts = options(mnt.with_file_name("options"))?;
        let fuse = is_set(&opts, "fuse");
        let placeholder = if fuse { mnt.with_file_name("broker") } else { mnt.to_path_buf() };
        if fuse {
            // One may be left if its broker died.
            fuse::unmount(mnt, self.patience())?;
            mkdir(&placeholder, 0o700)?;
        }
        let share = config::share(&self.opt.config, &opts["share"])?;
        let user = look_up(&opts["user"])?;
        let run_as = look_up(&self.opt.broker_user)?;

        if is_set(&opts, "htcondor") {
            let scratch = htcondor::scratch(&self.opt.docker_socket, name)?;
            let owner = fs::metadata(&scratch).map_err(context(scratch.display()))?.uid();
            if owner != user.uid {
                return Err(format!("option user: the job runs as user {owner}, not as {}", opts["user"]));
            }
            let file = mnt.with_file_name("scratch");
            fs::write(&file, scratch.as_os_str().as_bytes()).map_err(context(file.display()))?;
        }
        let report = mnt.with_file_name("report");
        fs::write(&report, "").map_err(context(report.display()))?;

        let unit = unit(name);
        let mut args = vec![
            "--quiet".to_string(),
            format!("--unit={unit}"),
            format!("--description=CephFS volume {name}"),
            // Wait for the broker to report that it is ready.
            "--service-type=notify".into(),
            format!("--property=TimeoutStartSec={}", timeout.as_secs()),
            // Ceph keeps a killed client's locks until its session times out.
            "--property=SendSIGKILL=no".into(),
            // Longer than the broker's own limit.
            "--property=TimeoutStopSec=330".into(),
            format!("--property=MemoryMax={}", self.opt.memory_max),
            "--property=LimitNOFILE=524288".into(),
            format!("--property=ReadWritePaths={} {}", placeholder.display(), report.display()),
        ];
        // We hand over the mount ourselves.
        let peer = if fuse { 0 } else { opts.get("peer_uid").map_or(Ok(0), |v| peer(v))? };
        // The last is to give the socket away.
        let chown = if peer == 0 { "" } else { " CAP_CHOWN" };
        args.push(format!("--property=CapabilityBoundingSet=CAP_SETUID CAP_SETGID CAP_DAC_READ_SEARCH{chown}"));
        args.extend(SANDBOX.iter().map(|p| format!("--property={p}")));
        if !in_home(&share.keyring) && !share.conf.as_deref().is_some_and(in_home) {
            args.push("--property=ProtectHome=yes".into());
        }
        // Last, so that they win.
        args.extend(self.opt.unit_properties.iter().map(|p| format!("--property={p}")));
        args.extend(["--".into(), self.opt.broker.display().to_string()]);
        // systemd would expand ${NAME}.
        let mut arg = |option: &str, value: &str| args.push(format!("--{option}={}", value.replace('$', "$$")));
        arg("placeholder", &placeholder.display().to_string());
        arg("report", &report.display().to_string());
        arg("root", &share.path);
        if let Some(path) = opts.get("path") {
            arg("path", path);
        }
        if let Some(show) = opts.get("show") {
            arg("show", show);
        }
        arg("uid", &user.uid.to_string());
        arg("gid", &user.gid.to_string());
        if !user.groups.is_empty() {
            let groups: Vec<_> = user.groups.iter().map(u32::to_string).collect();
            arg("groups", &groups.join(","));
        }
        if peer != 0 {
            arg("peer-uid", &peer.to_string());
        }
        arg("id", &share.client);
        arg("keyring", &share.keyring);
        if let Some(conf) = &share.conf {
            arg("conf", conf);
        }
        if let Some(fs) = &share.fs {
            arg("fs", fs);
        }
        if let Some(mb) = share.readahead_mb {
            arg("ceph-option", &format!("client_readahead_max_bytes={}", u64::from(mb) << 20));
            // Otherwise the smaller of the two limits applies.
            arg("ceph-option", "client_readahead_max_periods=0");
        }
        if let Some(max) = share.max_files {
            arg("max-open-nodes", &max.to_string());
        }
        if is_set(&opts, "report") {
            // The guest may never look at the volume, which is no failure, or
            // do so late. Whoever asks for reports ends the volume as well.
            arg("connect-timeout", "0");
        }
        arg("run-as-uid", &run_as.uid.to_string());
        arg("run-as-gid", &run_as.gid.to_string());
        for (key, option) in
            [("read_only", "--read-only"), ("nosuid", "--nosuid"), ("nodev", "--nodev"), ("noexec", "--noexec")]
        {
            // A real mount has the last three itself, and need not hide anything.
            if is_set(&opts, key) && (!fuse || key == "read_only") {
                args.push(option.into());
            }
        }
        if fuse {
            args.push("--fuse".into());
        }

        if is_set(&opts, "report") {
            args.push("--must-be-unused".into());
        }

        // A failed unit of this name may be left from an earlier attempt.
        systemctl(&["reset-failed", &unit])?;
        let out = systemd("systemd-run", &args)?;
        if out.status.success() {
            if !fuse {
                return Ok(());
            }
            let flags = fuse::Flags { read_only: is_set(&opts, "read_only"), noexec: is_set(&opts, "noexec") };
            return fuse::mount(name, mnt, &placeholder, flags).inspect_err(|_| {
                let _ = systemctl(&["stop", "--no-block", &unit]);
            });
        }
        let status = systemctl(&["show", "--property=StatusText", "--value", &unit])?;
        let reason = String::from_utf8_lossy(&status.stdout).trim().to_string();
        systemctl(&["reset-failed", &unit])?;
        if reason.is_empty() {
            Err(format!("CephFS did not mount: {}", String::from_utf8_lossy(&out.stderr).trim()))
        } else {
            Err(format!("CephFS did not mount: {reason}"))
        }
    }

    /// Wait for the broker to say that everything is in Ceph.
    fn wait_for_data(&self, name: &str, report: &Path) -> Fallible<()> {
        let deadline = Instant::now() + Duration::from_secs(self.opt.unmount_timeout.into());
        loop {
            // In this order: it reports before it exits.
            let gone = systemctl(&["show", "--property=ActiveState", "--value", &unit(name)])
                .is_ok_and(|out| ["inactive", "failed"].contains(&String::from_utf8_lossy(&out.stdout).trim()));
            // The broker is not to be trusted with more memory than this.
            let mut text = Vec::new();
            let read = fs::File::open(report).and_then(|f| f.take(4096).read_to_end(&mut text));
            read.map_err(context(report.display()))?;
            match String::from_utf8_lossy(&text).trim() {
                "ok" => return Ok(()),
                "" if gone => return Err("its broker died".into()),
                "" if Instant::now() >= deadline => {
                    return Err(format!("its data was not written within {} seconds", self.opt.unmount_timeout));
                }
                "" => thread::sleep(Duration::from_millis(100)),
                why => return Err(one_line(why)),
            }
        }
    }

    /// End the use of a volume. With the report option, fail unless all data
    /// is in Ceph, and keep the volume: a caller that missed the answer can ask
    /// again, until it removes the volume.
    pub fn unmount(&self, name: &str) -> Fallible<()> {
        let dir = self.dir(name)?;
        let file = dir.join("options");
        if !file.exists() || !is_set(&options(file)?, "report") {
            // A volume serves one container, so it ends with that container.
            return self.remove(name);
        }
        let _busy = self.claim(name)?;
        // First, so that nothing is left on its way to the broker.
        let unmounted = fuse::unmount(&dir.join("mnt"), self.patience());
        systemctl(&["stop", "--no-block", &unit(name)])?;
        unmounted.map_err(|why| format!("CephFS volume {name}: {why}"))?;
        let report = dir.join("report");
        if !report.exists() {
            // Never mounted.
            return Ok(());
        }
        self.wait_for_data(name, &report).map_err(|why| format!("CephFS volume {name}: {why}"))
    }

    pub fn remove(&self, name: &str) -> Fallible<()> {
        let dir = self.dir(name)?;
        let _busy = self.claim(name)?;
        let unmounted = fuse::unmount(&dir.join("mnt"), self.patience());
        // Docker must not wait for a slow Ceph to say goodbye.
        systemctl(&["stop", "--no-block", &unit(name)])?;
        if let Err(e) = unmounted {
            eprintln!("volume {name}: {e}");
        }
        // Except that the job's end hangs on it. Docker reports that only once
        // we are done here.
        match fs::read(dir.join("scratch")) {
            Ok(scratch) => {
                let scratch = Path::new(OsStr::from_bytes(&scratch));
                if let Err(why) = self.wait_for_data(name, &dir.join("report")) {
                    eprintln!("volume {name}: telling HTCondor to run the job again: {why}");
                    // Clean up even if that is not possible.
                    if let Err(e) = htcondor::fail(scratch, &format!("CephFS volume {name}: {why}")) {
                        eprintln!("volume {name}: cannot tell HTCondor: {}: {e}", scratch.display());
                    }
                }
            }
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => return Err(context(dir.display())(e)),
        }
        // One that crashed would stay in systemd's list.
        systemctl(&["reset-failed", &unit(name)])?;
        self.discard(&dir)
    }
}

#[cfg(test)]
mod tests {
    use super::{check_name, check_path, check_show, one_line};

    #[test]
    fn names_are_safe_in_paths_and_units() {
        for good in ["a", "staging_slot1_3_100_0", "A.b-c"] {
            assert!(check_name(good).is_ok(), "{good}");
        }
        for bad in ["", ".", "..", "-x", "a/b", "a b", "a@b", "a%i", &"a".repeat(129)] {
            assert!(check_name(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn errors_fit_on_a_line() {
        assert_eq!(one_line("a  b\n\tc\x1b[1m\n"), "a b c [1m");
        assert_eq!(one_line(&"é".repeat(500)), "é".repeat(500));
        assert_eq!(one_line(&"é".repeat(501)), "é".repeat(500) + "...");
    }

    #[test]
    fn show_names_classes() {
        for good in ["user", "user+group", "group+world+user"] {
            assert!(check_show(good).is_ok(), "{good}");
        }
        for bad in ["", "all", "user+", "user,group", "User"] {
            assert!(check_show(bad).is_err(), "{bad:?}");
        }
    }

    #[test]
    fn paths_stay_below_the_share() {
        for good in ["a", "a/alice", "a b/%i", "..a/.b", "-x"] {
            assert!(check_path(good).is_ok(), "{good}");
        }
        for bad in ["", "/", "/a", "a/", "a//b", ".", "..", "a/..", "../a", "a/./b", "a\0b"] {
            assert!(check_path(bad).is_err(), "{bad:?}");
        }
    }
}
