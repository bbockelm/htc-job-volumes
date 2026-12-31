"""Runs in the Enterprise Linux container of dev/plugin-test."""
import http.client, json, os, re, socket, stat, subprocess, sys, threading, time

CONF = "/etc/kata-cephfs.conf"
STATE = "/run/kata-cephfs/volumes"
IMAGE = "busybox"


def run(*cmd, ok=True):
    p = subprocess.run(cmd, stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True, timeout=120)
    if ok is not None and (p.returncode == 0) != ok:
        sys.exit(f"{' '.join(cmd)}: exit {p.returncode}\n{p.stdout}")
    return p.stdout.strip()


def wait(what, test, seconds=20):
    end = time.time() + seconds
    while not test():
        if time.time() > end:
            sys.exit(f"timed out: {what}\n" + run("journalctl", "-n", "30", "--no-pager", ok=None))
        time.sleep(0.2)


def mount(name, *opts, target="/data"):
    # What HTCondor builds from DOCKER_VOLUME_DIR_xxx and _MOUNT_OPTS.
    spec = [f"type=volume,source={name},target={target},volume-nocopy,volume-driver=cephfs"]
    return ",".join(spec + [f"volume-opt={o}" for o in opts])


def create(container, name, *opts, ok=True):
    return run("docker", "create", "--name", container, "--mount", mount(name, *opts), IMAGE, "sleep", "600", ok=ok)


def state(name):
    return run("systemctl", "show", "-P", "ActiveState", f"cephfs-volume-{name}.service")


def gone(name):
    return state(name) == "inactive" and not os.path.exists(f"{STATE}/{name}")


def router(name, greet=True):
    s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET)
    s.connect(f"{STATE}/{name}/mnt/.cephfs-broker.sock")
    if greet:
        assert s.recvmsg(65536, 65536)[0], "no greeting"
    return s


class Files:
    """Enough of the router's side of the protocol to read and write files."""
    LANE = 1 << 20

    def __init__(self, control):
        _, fds, _, _ = socket.recv_fds(control, 65536, 253)
        self.lane, self.memory = socket.socket(fileno=fds[0]), fds[1]
        self.rest = fds[2:]

    @staticmethod
    def number(n):
        out = b""
        while n > 127:
            out, n = out + bytes([n & 127 | 128]), n >> 7
        return out + bytes([n])

    def call(self, kind, *fields):
        """Strings go with their length; the reply is a list of numbers."""
        text = lambda f: self.number(len(f)) + f
        self.lane.send(self.number(kind) + b"".join(text(f) if isinstance(f, bytes) else self.number(f) for f in fields))
        reply, out, shift = self.lane.recv(65536), [0], 0
        assert reply, "the broker is gone"
        for byte in reply:
            out[-1] |= (byte & 127) << shift
            shift += 7
            if byte < 128:
                out.append(0)
                shift = 0
        return out[:-1]

    def lookup(self, parent, name):
        kind, node, *_ = self.call(1, parent, name)
        assert kind == 2, (name, kind, node)
        return node

    def write(self, parent, name, data, sync=True):
        kind, *_, fh = self.call(14, parent, name, 0o644, os.O_RDWR)
        assert kind == 3, (name, kind)
        for off in range(0, len(data), self.LANE):
            part = data[off:off + self.LANE]
            os.pwrite(self.memory, part, 0)
            assert self.call(16, fh, off, len(part), 0, 0) == [6, len(part)]
        assert not sync or self.call(18, fh, 0) == [0], "fsync"
        return fh

    def read(self, fh, off, size):
        kind, n = self.call(15, fh, off, size)
        assert kind == 6
        return os.pread(self.memory, n, self.LANE - n)

    def close(self):
        self.lane.close()
        for fd in [self.memory, *self.rest]:
            os.close(fd)


def process(name):
    pid = run("systemctl", "show", "-P", "MainPID", f"cephfs-volume-{name}.service")
    status = dict(l.split(":", 1) for l in open(f"/proc/{pid}/status").read().splitlines())
    return open(f"/proc/{pid}/cmdline").read().split("\0"), status["Uid"].split()


def test_lifecycle():
    create("c1", "v1", "share=SHARED", "user=alice")
    assert state("v1") == "inactive", "the broker must wait for docker start"
    run("docker", "start", "c1")
    assert state("v1") == "active"
    args, uids = process("v1")
    for a in ("--uid=1001", "--gid=1001", "--groups=2000", "--root=/shared"):
        assert a in args, (a, args)
    assert uids[0] == run("id", "-u", "cephfs-broker"), uids
    assert run("systemctl", "show", "-P", "MemoryMax", "cephfs-volume-v1.service") == str(4 << 30)
    assert stat.S_IMODE(os.stat(STATE).st_mode) == 0o700
    assert ".cephfs-broker.sock" in run("docker", "exec", "c1", "ls", "-a", "/data")
    vm = router("v1")
    run("docker", "kill", "c1")
    wait("broker gone", lambda: gone("v1"))
    vm.close()
    run("docker", "rm", "c1")
    # The same name again, as after a checkpoint.
    create("c1", "v1", "share=SHARED", "user=alice")
    run("docker", "start", "c1")
    run("docker", "rm", "-f", "c1")
    wait("broker gone again", lambda: gone("v1"))


def test_sandboxed_broker_moves_data():
    create("c1", "d1", "share=SHARED", "user=alice", "path=alice")
    run("docker", "start", "c1")
    control = router("d1", greet=False)
    files = Files(control)
    data = os.urandom(5 << 20) + b"end"
    fh = files.write(1, b"moved", data)
    got = b"".join(files.read(fh, off, 1 << 20) for off in range(0, len(data), 1 << 20))
    assert got == data
    assert files.call(21, fh) == [0]
    assert files.lookup(1, b"moved")
    assert files.call(9, 1, b"moved") == [0]
    pid = run("systemctl", "show", "-P", "MainPID", "cephfs-volume-d1.service")
    status = dict(l.split(":", 1) for l in open(f"/proc/{pid}/status").read().splitlines())
    caps = [status[c].strip() for c in ("CapInh", "CapPrm", "CapEff", "CapAmb")]
    assert set(caps) == {"0" * 16} and status["NoNewPrivs"].strip() == "1" and status["Seccomp"].strip() == "2", status
    for d in ("/etc", "/usr", "/var", "/run", STATE, f"{STATE}/d1"):
        assert "Read-only" in run("nsenter", "-t", pid, "-m", "touch", f"{d}/probe", ok=False), d
    print(run("systemd-analyze", "security", "--no-pager", "cephfs-volume-d1.service", ok=None).splitlines()[-1])
    control.close()
    files.close()
    wait("broker gone", lambda: state("d1") == "inactive")
    log = run("journalctl", "-u", "cephfs-volume-d1.service", "-o", "cat", "--no-pager")
    print("Landlock:", "missing" if "without Landlock" in log else "used")
    for bad in ("Unknown", "ignoring", "Failed", "dumped"):
        assert bad not in log, log
    run("docker", "rm", "-f", "c1")
    wait("volume gone", lambda: gone("d1"))


def job(name, *opts, command="exit 0", nested=False, label="True", owner=1001, during=lambda: None):
    """Run a container the way HTCondor does; return what its starter would find."""
    slot = f"/execute/dir_{name}"
    scratch = slot + "/scratch" if nested else slot
    os.makedirs(scratch)
    open(scratch + "/.job.ad", "w").close()
    os.chown(scratch, owner, owner)
    run("docker", "create", "--name", name, "--label", f"org.htcondorproject={label}", "--volume", f"{slot}:{slot}",
        "--workdir", scratch, "--user", "1001:1001", "--mount", mount(name, "share=SHARED", "user=alice", "htcondor=true", *opts),
        IMAGE, "sh", "-c", f"while [ ! -e go ]; do sleep 0.1; done; {command}")
    waiting = subprocess.Popen(["docker", "start", "-a", name], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, text=True)
    wait("start", lambda: state(name) == "active" or waiting.poll() is not None)
    if waiting.poll() is None:
        during()
        open(scratch + "/go", "w").close()
    out = waiting.communicate(timeout=60)[0]
    # At once, as the starter does.
    failure = scratch + "/.job_wrapper_failure"
    found = open(failure).read().strip() if os.path.exists(failure) else None
    if found is not None:
        assert os.stat(failure).st_uid == 1001
    run("docker", "rm", name)
    return waiting.returncode, found, out


def test_htcondor_learns_of_failures():
    def write(name, close=True):
        control = router(name, greet=False)
        files = Files(control)
        fh = files.write(files.lookup(1, b"alice"), name.encode(), os.urandom(3 << 20), sync=False)
        if close:
            assert files.call(21, fh) == [0]
        return control, files

    assert job("h1", during=lambda: write("h1"))[:2] == (0, None)
    assert job("h2", nested=True)[:2] == (0, None)
    wait("volumes gone", lambda: gone("h1") and gone("h2"))
    crash = lambda name: lambda: os.kill(int(run("systemctl", "show", "-P", "MainPID", f"cephfs-volume-{name}.service")), 9)
    assert job("h3", during=crash("h3"))[:2] == (0, "CephFS volume h3: its broker died")
    assert job("h4", during=crash("h4"), nested=True, command="exit 5")[:2] == (5, "CephFS volume h4: its broker died")
    said = job("h5", during=crash("h5"), command="echo from the wrapper > .job_wrapper_failure; exit 1")
    assert said[:2] == (1, "from the wrapper"), said
    wait("volumes gone", lambda: gone("h3") and gone("h4") and gone("h5"))
    code, _, out = job("h6", label="other")
    assert code != 0 and "is not used by an HTCondor job" in out, out
    code, _, out = job("h8", owner=1002)
    assert code != 0 and "the job runs as user 1002, not as alice" in out, out


def ask(method, name, **opts):
    """Call the plugin without Docker; return what it says went wrong."""
    c = http.client.HTTPConnection("plugin", timeout=60)
    c.sock = socket.socket(socket.AF_UNIX)
    c.sock.settimeout(60)
    c.sock.connect("/run/kata-cephfs/plugin.sock")
    c.request("POST", f"/VolumeDriver.{method}", json.dumps({"Name": name, "ID": "1", "Opts": opts}))
    return json.loads(c.getresponse().read()).get("Err", "")


def mounted(name):
    for method in ("Create", "Mount"):
        said = ask(method, name, share="SHARED", user="alice", report="true")
        assert said == "", said


def test_caller_learns_of_failures():
    # Written, but neither synced nor closed.
    mounted("r1")
    control = router("r1", greet=False)
    files = Files(control)
    files.write(files.lookup(1, b"alice"), b"r1", os.urandom(3 << 20), sync=False)
    control.close()
    files.close()
    assert ask("Unmount", "r1") == ""
    assert os.path.exists(f"{STATE}/r1"), "the answer must stay available"
    assert [ask("Unmount", "r1"), ask("Remove", "r1")] == ["", ""]
    wait("volume gone", lambda: gone("r1"))
    # The guest never looked.
    mounted("r2")
    assert "--connect-timeout=0" in process("r2")[0]
    assert [ask("Unmount", "r2"), ask("Remove", "r2")] == ["", ""]
    # Never mounted, or not there.
    assert ask("Create", "r3", share="SHARED", user="alice", report="true") == ""
    assert [ask(m, "r3") for m in ("Unmount", "Remove", "Unmount", "Remove")] == [""] * 4
    # The answer outlives the plugin.
    mounted("r4")
    os.kill(int(run("systemctl", "show", "-P", "MainPID", "cephfs-volume-r4.service")), 9)
    died = "CephFS volume r4: its broker died"
    assert ask("Unmount", "r4") == died
    run("systemctl", "restart", "cephfs-volume-plugin.service")
    assert [ask("Unmount", "r4"), ask("Remove", "r4"), ask("Unmount", "r4")] == [died, "", ""]
    # A volume can be used again before it is removed.
    mounted("r5")
    assert [ask(m, "r5") for m in ("Unmount", "Mount", "Unmount", "Remove")] == [""] * 4
    wait("volumes gone", lambda: all(gone(f"r{i}") for i in range(2, 6)))
    # The guest is not done. That stays a failure, even once it has gone.
    mounted("r8")
    control = router("r8", greet=False)
    files = Files(control)
    files.write(files.lookup(1, b"alice"), b"r8", b"some of it")
    in_use = "CephFS volume r8: it was still in use"
    assert ask("Unmount", "r8") == in_use
    control.close()
    files.close()
    assert [ask("Unmount", "r8"), ask("Remove", "r8")] == [in_use, ""]
    # It is just about to go.
    mounted("r9")
    control = router("r9")
    threading.Timer(2, control.close).start()
    assert [ask("Unmount", "r9"), ask("Remove", "r9")] == ["", ""]
    wait("volumes gone", lambda: gone("r8") and gone("r9"))
    assert "exclude each other" in ask("Create", "r6", share="SHARED", user="alice", report="true", htcondor="true")


def test_share_settings():
    create("c1", "v5", "share=FAST", "user=alice")
    run("docker", "start", "c1")
    args, _ = process("v5")
    for a in ("client_readahead_max_bytes=67108864", "client_readahead_max_periods=0"):
        assert f"--ceph-option={a}" in args, (a, args)
    assert "--max-open-nodes=3000000" in args, args
    run("docker", "rm", "-f", "c1")
    wait("broker gone", lambda: gone("v5"))


def test_path():
    for name, path in (("p1", "alice"), ("p2", "odd ${HOME} %i")):
        create("c1", name, "share=SHARED", "user=alice", f"path={path}")
        run("docker", "start", "c1")
        args, _ = process(name)
        assert not [a for a in args if a.startswith("--show")], args
        assert "--root=/shared" in args and f"--path={path}" in args, args
        run("docker", "rm", "-f", "c1")
        wait("broker gone", lambda: gone(name))


def test_show():
    create("c1", "s1", "share=PROJECTS", "user=alice", "show=user+group")
    run("docker", "start", "c1")
    assert "--show=user+group" in process("s1")[0]
    run("docker", "rm", "-f", "c1")
    wait("broker gone", lambda: gone("s1"))


def test_router_of_the_user():
    for i, peer in enumerate(("alice", "1001")):
        name = f"p{i}"
        create("c1", name, "share=SHARED", "user=alice", f"peer_uid={peer}")
        run("docker", "start", "c1")
        mnt = f"{STATE}/{name}/mnt"
        for path in (mnt, mnt + "/.cephfs-broker.sock"):
            assert os.lstat(path).st_uid == 1001, path
        code = ("import os, socket, sys\nos.chdir(sys.argv[1]); os.setgroups([]); os.setgid(1001); os.setuid(int(sys.argv[2]))\n"
                "s = socket.socket(socket.AF_UNIX, socket.SOCK_SEQPACKET); s.connect('.cephfs-broker.sock')\n"
                "assert s.recvmsg(65536, 65536)[0], 'no greeting'")
        for uid, works in (("0", False), ("1001", True)):
            got = subprocess.run([sys.executable, "-c", code, mnt, uid], capture_output=True, text=True)
            assert (got.returncode == 0) == works, (uid, got.stderr)
        run("docker", "rm", "-f", "c1")
        wait("broker gone", lambda: gone(name))


def test_several_at_once():
    names = [f"m{i}" for i in range(4)]
    for n in names:
        create(n, n, "share=shared", "user=bob")
    procs = [subprocess.Popen(["docker", "start", n], stdout=subprocess.DEVNULL) for n in names]
    assert all(p.wait(60) == 0 for p in procs)
    assert all(state(n) == "active" for n in names)
    run("docker", "rm", "-f", *names)
    wait("all gone", lambda: all(gone(n) for n in names))


def test_volume_serves_one_container():
    create("c1", "v2", "share=SHARED", "user=alice")
    create("c2", "v2", "share=SHARED", "user=alice")
    run("docker", "start", "c1")
    assert "in use" in run("docker", "start", "c2", ok=False)
    assert state("v2") == "active", "the first container keeps its volume"
    run("docker", "rm", "-f", "c1", "c2")


def test_mistakes_are_explained():
    for opts, want in [
        (["user=alice"], "option share is required"),
        (["share=SHARED"], "option user is required"),
        (["share=NONE", "user=alice"], "NONE_PATH is not set"),
        (["share=SHARED", "user=nobody-here"], "there is no user nobody-here"),
        (["share=SHARED", "user=alice", "root=/"], "unknown option root"),
        (["share=SHARED", "user=alice", "path=../outside"], "option path must name a directory below the share"),
        (["share=SHARED", "user=alice", "show=all"], "option show must be user, group, or world"),
        (["share=SHARED", "user=alice", "peer_uid=nobody-here"], "there is no user nobody-here"),
        (["share=SHARED", "user=alice", "peer_uid=4294967295"], "option peer_uid must be"),
        (["share=SHARED", "user=alice", "nosuid=1"], "option nosuid must be true or false"),
        (["share=TYPO", "user=alice"], "TYPO_READAHEAD_MB must be a positive whole number"),
    ]:
        out = create("bad", "bad", *opts, ok=False)
        assert want in out, out
    for user, share, path, want in [("root", "SHARED", "alice", "refusing to serve files as root"),
                                    ("alice", "MISSING", "alice", "No such file"),
                                    ("alice", "NOKEY", "alice", "no key for client.other"),
                                    ("alice", "SHARED", "bob/inside", "Permission denied"),
                                    ("alice", "SHARED", "link", "symbolic links are not followed")]:
        create("bad", "bad", f"share={share}", f"user={user}", f"path={path}")
        start = time.time()
        out = run("docker", "start", "bad", ok=False)
        assert want in out, out
        assert time.time() - start < 20, "failed slowly"
        # HTCondor reads the reason from here.
        assert want in run("docker", "inspect", "-f", "{{.State.Error}}", "bad")
        assert gone("bad"), "a failed mount must not leave its volume behind"
        run("docker", "rm", "bad")


def test_plugin_restart_leaves_containers_alone():
    create("c1", "v3", "share=SHARED", "user=alice", "read_only=true", "nosuid=true", "nodev=true", "noexec=true")
    run("docker", "start", "c1")
    vm = router("v3")
    for flag in ("--read-only", "--nosuid", "--nodev", "--noexec"):
        assert flag in process("v3")[0], flag
    run("systemctl", "restart", "cephfs-volume-plugin.service")
    assert state("v3") == "active"
    run("docker", "rm", "-f", "c1")
    wait("broker gone", lambda: gone("v3"))
    vm.close()


class unreachable:
    """Ceph's monitor does not answer inside the "with" block."""
    def __enter__(self):
        self.rule = ["OUTPUT", "-d", re.search(r"v2:([\d.]+):", open("/etc/ceph/ceph.conf").read())[1], "-j", "DROP"]
        run("iptables", "-I", *self.rule)

    def __exit__(self, *_):
        run("iptables", "-D", *self.rule)


def test_interrupted_mount_is_undone():
    create("idle", "v7", "share=SHARED", "user=alice")
    create("c1", "v6", "share=SHARED", "user=alice")
    with unreachable():
        start = subprocess.Popen(["docker", "start", "c1"], stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
        wait("mounting", lambda: state("v6") == "activating")
        run("systemctl", "restart", "cephfs-volume-plugin.service")
        assert start.wait(60) != 0
        run("docker", "volume", "ls")
        wait("broker gone", lambda: gone("v6"))
    assert os.path.exists(f"{STATE}/v7"), "a volume not yet mounted must stay"
    run("docker", "rm", "-f", "c1", "idle")
    run("docker", "volume", "rm", "-f", "v7")


def test_unreachable_ceph_is_given_up_on():
    dropin = "/run/systemd/system/cephfs-volume-plugin.service.d"
    os.makedirs(dropin)
    with open(dropin + "/t.conf", "w") as f:
        f.write("[Service]\nExecStart=\nExecStart=/usr/libexec/cephfs-volume-plugin --mount-timeout=8 --unmount-timeout=6 --unit-property=TasksMax=300\n")
    run("systemctl", "daemon-reload")
    run("systemctl", "restart", "cephfs-volume-plugin.service")
    create("c1", "v8", "share=SHARED", "user=alice")
    with unreachable():
        start = time.time()
        run("docker", "start", "c1", ok=False)
        assert time.time() - start < 20, "gave up slowly"
        wait("broker gone", lambda: gone("v8"), 5)
    run("docker", "rm", "-f", "c1")
    dropped = unreachable()
    held = []
    def lose():
        control = router("h7", greet=False)
        files = Files(control)
        fh = files.write(files.lookup(1, b"alice"), b"h7", b"start", sync=False)
        dropped.__enter__()
        assert files.call(16, fh, 0, 100000, 0, 0) == [6, 100000]
        held.append((control, files))
    try:
        start = time.time()
        code, found, _ = job("h7", during=lose)
        assert code == 0 and "was not written within 6 seconds" in found, found
        assert time.time() - start < 30
    finally:
        dropped.__exit__()
    mounted("r7")
    control = router("r7", greet=False)
    files = Files(control)
    fh = files.write(files.lookup(1, b"alice"), b"r7", b"start", sync=False)
    with unreachable():
        assert files.call(16, fh, 0, 100000, 0, 0) == [6, 100000]
        control.close()
        files.close()
        said = ask("Unmount", "r7")
        assert said == "CephFS volume r7: its data was not written within 6 seconds", said
    # Now it is.
    wait("the data", lambda: ask("Unmount", "r7") == "", 60)
    assert ask("Remove", "r7") == ""
    create("c1", "v9", "share=SHARED", "user=alice")
    run("docker", "start", "c1")
    assert run("systemctl", "show", "-P", "TasksMax", "cephfs-volume-v9.service") == "300"
    run("docker", "rm", "-f", "c1")
    wait("broker gone", lambda: gone("v9"))
    os.remove(dropin + "/t.conf")
    run("systemctl", "daemon-reload")
    run("systemctl", "restart", "cephfs-volume-plugin.service")


def test_broker_leaves_with_its_vm():
    create("c1", "v4", "share=SHARED", "user=alice")
    run("docker", "start", "c1")
    router("v4").close()
    wait("broker gone", lambda: state("v4") == "inactive")
    run("docker", "rm", "-f", "c1")
    wait("volume gone", lambda: gone("v4"))


wait("systemd", lambda: run("systemctl", "is-active", "docker", ok=None) == "active", 60)
run("rpm", "-i", "/tmp/kata-cephfs.rpm")
run("groupadd", "-g", "2000", "project")
for name, uid in (("alice", "1001"), ("bob", "1002")):
    run("useradd", "-M", "-u", uid, "-G", "project", name)
with open(CONF, "a") as f:
    for share, path, client in (("SHARED", "/shared", "admin"), ("MISSING", "/nowhere", "admin"), ("NOKEY", "/shared", "other"),
                                ("FAST", "/shared", "admin"), ("PROJECTS", "/projects", "admin"), ("TYPO", "/shared", "admin")):
        f.write(f"{share}_PATH = {path}\n{share}_CEPH_CLIENT = {client}\n{share}_CEPH_FS = cephfs\n"
                f"{share}_CEPH_KEYRING = /etc/ceph/ceph.client.admin.keyring\n")
    f.write("FAST_READAHEAD_MB = 64\nFAST_MAX_FILES = 3000000\nTYPO_READAHEAD_MB = 64M\n")
# Docker is already running, and must not need a restart.
run("systemctl", "enable", "--now", "cephfs-volume-plugin.socket")
run("docker", "pull", "-q", IMAGE)
for name, test in list(globals().items()):
    if name.startswith("test_"):
        test()
        print("ok", name, flush=True)
run("systemctl", "restart", "docker")
run("rpm", "-e", "kata-cephfs")
print("ok package removed; no leaks:", os.listdir(STATE))
