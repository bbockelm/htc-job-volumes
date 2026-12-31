#!/usr/bin/env python3
"""Runs inside the guest, as guest root, with CephFS at /staging.

Guest root stands for a job that has taken over its own kernel.
"""
import errno
import fcntl
import mmap
import os
import stat
import subprocess
import sys
import time
import traceback

S = "/staging"
HOME = S + "/alice"
JOB = 1001
# Whether the container runs as root, and not as the job's user.
ROOT = os.path.exists("/root-container")
TESTS = []


def test(f):
    TESTS.append(f)
    return f


def fails(want, f, *args):
    try:
        f(*args)
    except OSError as e:
        assert e.errno in want, f"got {e!r}"
        return
    raise AssertionError(f"{getattr(f, '__name__', f)}{args} should have failed")


def as_user(uid, f, groups=()):
    """Run f in a child as uid; report its exception here."""
    r, w = os.pipe()
    pid = os.fork()
    if pid == 0:
        try:
            os.setgroups(groups)
            os.setresgid(uid, uid, uid)
            os.setresuid(uid, uid, uid)
            f()
        except BaseException:
            os.write(w, traceback.format_exc().encode())
        os._exit(0)
    os.close(w)
    with os.fdopen(r) as p:
        text = p.read()
    os.waitpid(pid, 0)
    assert not text, text


def sh(cmd, **kw):
    r = subprocess.run(cmd, shell=True, capture_output=True, text=True, **kw)
    assert r.returncode == 0, f"{cmd}: {r.stdout}{r.stderr}"
    return r.stdout


@test
def placeholder_is_hidden():
    assert ".cephfs-broker.sock" not in os.listdir(S)
    assert "alice" in os.listdir(S)
    assert os.stat(S).st_dev != os.stat("/").st_dev


@test
def job_user_can_work():
    def work():
        os.mkdir(HOME + "/e2e")
        os.chdir(HOME + "/e2e")
        data = os.urandom(5_000_001)
        with open("data", "wb") as f:
            f.write(data)
        with open("data", "rb") as f:
            assert f.read() == data
        os.truncate("data", 1000)
        assert open("data", "rb").read() == data[:1000]
        with open("data", "ab") as f:
            f.write(b"tail")
        assert open("data", "rb").read() == data[:1000] + b"tail"
        fd = os.open("data", os.O_RDWR | os.O_APPEND)
        os.lseek(fd, 0, os.SEEK_SET)
        os.write(fd, b"!")
        # Once O_APPEND is off, writes go where they are told to.
        fcntl.fcntl(fd, fcntl.F_SETFL, 0)
        os.pwrite(fd, b"T", 1000)
        assert os.pread(fd, 100, 1000) == b"Tail!"
        os.close(fd)
        fd = os.open("read-only", os.O_RDWR | os.O_CREAT, 0o444)
        os.ftruncate(fd, 10)
        assert os.fstat(fd).st_size == 10
        os.close(fd)
        os.unlink("read-only")
        os.rename("data", "renamed")
        os.link("renamed", "hard")
        os.symlink("renamed", "soft")
        assert os.stat("soft").st_nlink == 2
        assert os.stat("hard").st_uid == JOB
        os.chmod("hard", 0o640)
        os.utime("hard", ns=(1_000_000_005, 2_000_000_007))
        s = os.stat("renamed")
        assert (s.st_mode & 0o777, s.st_atime_ns, s.st_mtime_ns) == (0o640, 1_000_000_005, 2_000_000_007)
        if os.path.exists("/xattr"):
            os.setxattr("hard", "user.k", b"v")
            assert os.getxattr("renamed", "user.k") == b"v"
        else:
            fails([errno.EOPNOTSUPP], os.setxattr, "hard", "user.k", b"v")
        for i in range(500):
            open(f"n{i}", "w").close()
        assert len(os.listdir(".")) == 503
        assert os.statvfs(".").f_blocks > 0
    as_user(JOB, work)


@test
def guest_root_gains_nothing():
    # The guest kernel would allow all of this; only the broker refuses.
    fails([errno.EACCES], os.listdir, S + "/bob")
    fails([errno.EACCES], open, S + "/bob/secret")
    fails([errno.EACCES], open, S + "/bob-open/private")
    fails([errno.EACCES], open, S + "/bob-open/public", "r+")
    fails([errno.EACCES], os.mkdir, S + "/bob-open/x")
    fails([errno.EPERM, errno.EACCES], os.chmod, S + "/bob-open/public", 0o777)
    fails([errno.EPERM, errno.EACCES], os.chown, S + "/bob-open/public", JOB, JOB)
    fails([errno.EPERM, errno.EACCES], os.chown, S + "/bob", 0, 0)


@test
def guest_impersonation_gains_nothing():
    def bob():
        fails([errno.EACCES], os.listdir, S + "/bob")
        fails([errno.EACCES], open, S + "/bob/secret")
    as_user(1002, bob)


@test
def files_made_by_guest_root_belong_to_the_job():
    with open(HOME + "/by-root", "w") as f:
        f.write("x")
    assert os.stat(HOME + "/by-root").st_uid == JOB
    os.chmod(HOME + "/by-root", 0o4755)
    fails([errno.EPERM], os.chown, HOME + "/by-root", 0, 0)


@test
def dotdot_stays_inside():
    assert sorted(os.listdir(S + "/../staging")) == sorted(os.listdir(S))
    assert os.path.exists(S + "/../etc/passwd")
    assert not os.path.exists(S + "/outside")


# Files on the host with these paths, and one in CephFS above each volume.
HOST_FILES = open("/host-files").read().split()
UP = "../" * 40


def reads_nothing(path):
    fails([errno.ENOENT], open, path)
    fails([errno.ENOENT], os.stat, path)


@test
def links_stay_in_the_guest():
    with open("/etc/guest-marker", "w") as f:
        f.write("guest")
    for d in (HOME, "/scratch"):
        def link(target):
            path = d + "/escape"
            if os.path.lexists(path):
                os.unlink(path)
            os.symlink(target, path)
            assert os.readlink(path) == target
            return path
        for host in HOST_FILES:
            reads_nothing(link(host))
            reads_nothing(link(UP + host))
            reads_nothing(link(os.path.dirname(host)) + "/" + os.path.basename(host))
            # O_CREAT through a link makes the guest's file, not the host's.
            parent = os.path.dirname(host)
            if os.path.isdir(parent):
                with open(link(host), "w") as f:
                    f.write("made in the guest")
                os.unlink(host)
        for target in ("/etc/guest-marker", UP + "etc/guest-marker"):
            assert open(link(target)).read() == "guest"
        os.unlink(d + "/escape")


@test
def share_root_shows_only_the_container():
    """Guest root can leave the container for the VM, and look at all it was given."""
    top = "/proc/1/root/mnt"
    for name in os.listdir(top):
        assert name.startswith("c" * 64), name
    os.symlink("/", top + "/escape")
    assert os.readlink(top + "/escape") == "/"
    os.symlink(UP, top + "/escape2")
    for host in HOST_FILES:
        for via in ("", "/..", "/../..", "/escape", "/escape2"):
            reads_nothing(top + via + host)
    os.unlink(top + "/escape")
    os.unlink(top + "/escape2")


@test
def projects_of_others_are_hidden():
    P = "/projects"
    for _ in range(2):
        assert sorted(os.listdir(P)) == ["hers", "ours"], os.listdir(P)
    for name in ("open", "theirs", "pass", "shut", "note", "closed-000", ".snap"):
        fails([errno.ENOENT], os.stat, f"{P}/{name}")
        fails([errno.ENOENT], os.stat, f"{P}/ours/../{name}")
        fails([errno.ENOENT], os.listdir, f"{P}/{name}")
        fails([errno.ENOENT, errno.EACCES], open, f"{P}/{name}", "w")
        fails([errno.ENOENT, errno.EACCES], os.mkdir, f"{P}/{name}")
    assert open(P + "/ours/file").read() == "ours"
    os.symlink("../theirs/file", P + "/ours/out")
    reads_nothing(P + "/ours/out")
    os.unlink(P + "/ours/out")
    with open(P + "/ours/made", "w") as f:
        f.write("x")
    assert os.stat(P + "/ours/made").st_gid == 2000
    fails([errno.EACCES], os.rename, P + "/ours/made", P + "/made")
    os.unlink(P + "/ours/made")


@test
def device_files_are_refused():
    for kind in (stat.S_IFBLK, stat.S_IFCHR):
        fails([errno.EPERM], os.mknod, HOME + "/dev", kind | 0o666, os.makedev(8, 0))


@test
def files_from_the_image_can_be_changed():
    I = "/image"
    os.unlink(I + "/deleted")
    assert not os.path.lexists(I + "/deleted")
    fails([errno.ENOENT], open, I + "/deleted")
    os.unlink(I + "/replaced")
    with open(I + "/replaced", "w") as f:
        f.write("new")
    with open(I + "/changed", "a") as f:
        f.write(" and more")
    assert open(I + "/changed").read() == "image and more"
    os.unlink(I + "/dir/file")
    os.rmdir(I + "/dir")
    os.mkdir(I + "/dir")
    assert os.listdir(I + "/dir") == []
    assert sorted(os.listdir(I)) == ["changed", "dir", "replaced"]


@test
def guest_root_cannot_make_devices_on_the_host():
    for kind, dev in ((stat.S_IFBLK, os.makedev(8, 0)), (stat.S_IFCHR, os.makedev(1, 3))):
        fails([errno.EPERM], os.mknod, "/scratch/dev", kind | 0o666, dev)
        fails([errno.EPERM], os.mknod, "/image/dev", kind | 0o666, dev)
    os.mkfifo("/scratch/fifo")
    os.unlink("/scratch/fifo")
    # What installing packages as root needs still works.
    for d in ("/image", "/scratch") if ROOT else ("/image",):
        owned = d + "/owned"
        with open(owned, "w") as f:
            f.write("x")
        os.chown(owned, 22222, 33333)
        os.chmod(owned, 0o4700)
        s = os.stat(owned)
        assert (s.st_uid, s.st_gid, s.st_mode & 0o7777) == (22222, 33333, 0o4700)
        assert open(owned).read() == "x"
        os.unlink(owned)


@test
def home_directory_on_nfs():
    H = "/home"
    if ROOT:
        # The server gives root no rights.
        fails([errno.EACCES], os.listdir, H)
        return

    def work():
        os.environ["HOME"] = H
        os.chdir(H)
        git = "git -c user.name=t -c user.email=t@example.com"
        sh(f"mkdir r && cd r && {git} init -q . && seq 1 2000 > f && {git} add f && {git} commit -qm one && {git} fsck --strict")
        data = os.urandom(3_000_001)
        with open("data", "wb") as f:
            f.write(data)
            f.flush()
            os.fsync(f.fileno())
        with open("data", "r+b") as f, mmap.mmap(f.fileno(), 0) as m:
            assert m[:] == data
        os.truncate("data", 1000)
        fd = os.open("read-only", os.O_RDWR | os.O_CREAT, 0o444)
        os.write(fd, b"written")
        os.ftruncate(fd, 3)
        os.close(fd)
        assert open("read-only").read() == "wri"
        os.rename("data", "renamed")
        os.link("renamed", "hard")
        os.symlink("renamed", "soft")
        os.mkfifo("fifo")
        os.mkdir("dir", 0o700)
        os.chmod("hard", 0o600)
        os.utime("hard", ns=(5, 7))
        assert (os.stat("soft").st_mtime_ns, os.stat("soft").st_nlink) == (7, 2)
        with open("open", "w+b") as f:
            f.write(b"still here")
            f.flush()
            os.unlink("open")
            f.seek(0)
            assert f.read() == b"still here"
        import sqlite3
        db = sqlite3.connect("db")
        db.execute("create table t (x)")
        db.executemany("insert into t values (?)", [(i,) for i in range(1000)])
        db.commit()
        assert db.execute("select sum(x) from t").fetchone() == (499500,)
        fails([errno.EPERM], os.chown, "dir", 0, 0)
    as_user(JOB, work)
    # Whoever the guest says is asking, it is the job's user.
    with open(H + "/by-root", "w") as f:
        f.write("x")
    assert os.stat(H + "/by-root").st_uid == JOB


@test
def data_on_a_filesystem_of_the_host():
    D = "/data"
    assert open(D + "/public").read() == "public"
    assert open(D + "/group").read() == "group"
    if ROOT:
        assert open(D + "/private").read() == "private"
    else:
        fails([errno.EACCES], open, D + "/private")
    fails([errno.EROFS, errno.EACCES], open, D + "/new", "w")
    fails([errno.EROFS, errno.EACCES], os.unlink, D + "/public")


@test
def mount_flags_of_the_host():
    def who(program):
        return subprocess.run([program, "-u"], capture_output=True, text=True, check=True).stdout.strip()

    def work():
        # Without nosuid, this makes its user root.
        assert who("/scratch/id") == "0"
        assert who("/data/id") == str(JOB)
        assert os.stat("/data/id").st_mode & 0o7777 == 0o755
        fails([errno.ENXIO, errno.ENODEV, errno.EACCES], open, "/data/null")
    if not ROOT:
        as_user(JOB, work)


@test
def volume_without_programs():
    path = "/projects/hers/script"

    def work():
        with open(path, "w") as f:
            f.write("#!/bin/sh\necho ran\n")
        os.chmod(path, 0o755)
        assert os.stat(path).st_mode & 0o7777 == 0o644
        fails([errno.EACCES], subprocess.run, [path])
        assert subprocess.run(["sh", path], capture_output=True).stdout == b"ran\n"
    as_user(JOB, work)
    fails([errno.EACCES], subprocess.run, [path])
    os.unlink(path)


@test
def guest_root_is_the_job_user_in_scratch():
    if ROOT:
        return
    path = "/scratch/by-root"
    with open(path, "w") as f:
        f.write("x")
    s = os.stat(path)
    assert (s.st_uid, s.st_gid) == (JOB, JOB)
    fails([errno.EPERM], os.chown, path, 0, 0)
    os.chown(path, JOB, 2000)
    os.unlink(path)


@test
def volume_of_one_directory():
    assert open("/mine/by-root").read() == "x"
    for name in ("bob", "bob-open", "alice", "project"):
        for via in ("", "/..", "/../.."):
            assert not os.path.exists(f"/mine{via}/{name}")
    for target in ("../bob-open/public", "/shared/bob-open/public", UP + "shared/bob-open/public"):
        os.symlink(target, "/mine/out")
        reads_nothing("/mine/out")
        os.unlink("/mine/out")
    # From the larger volume the same relative link leads somewhere.
    os.symlink("../bob-open/public", "/mine/out")
    assert open(HOME + "/out").read() == "bob's public"
    os.unlink("/mine/out")
    os.mkdir("/mine/made")
    assert os.stat("/mine/made").st_uid == JOB
    fails([errno.EXDEV], os.rename, "/mine/made", HOME + "/made2")


@test
def moves_between_filesystems():
    def work():
        fails([errno.EXDEV], os.rename, HOME + "/by-root", "/scratch/x")
        fails([errno.EXDEV], os.link, HOME + "/by-root", "/scratch/x")
        sh(f"cp {HOME}/e2e/renamed /scratch/copy && cmp {HOME}/e2e/renamed /scratch/copy")
        sh(f"mv /scratch/copy {HOME}/moved && cmp {HOME}/e2e/renamed {HOME}/moved")
        sh(f"cp {HOME}/moved {HOME}/moved2 && cmp {HOME}/moved {HOME}/moved2")
        # copy_file_range must still work on the passthrough mount.
        with open("/scratch/a", "wb") as f:
            f.write(b"abc" * 1000)
        with open("/scratch/a", "rb") as a, open("/scratch/b", "wb") as b:
            assert os.copy_file_range(a.fileno(), b.fileno(), 3000) == 3000
    as_user(JOB, work)


@test
def mmap_and_sparse_files():
    def work():
        path = HOME + "/e2e/map"
        with open(path, "w+b") as f:
            f.truncate(1 << 20)
            with mmap.mmap(f.fileno(), 0) as m:
                m[5000:5005] = b"hello"
                m.flush()
        with open(path, "rb") as f:
            f.seek(5000)
            assert f.read(5) == b"hello"
        with open(path, "rb") as f, mmap.mmap(f.fileno(), 0, prot=mmap.PROT_READ) as m:
            assert m[5000:5005] == b"hello" and m[-1] == 0
    as_user(JOB, work)


@test
def overwriting_a_colleagues_setuid_file():
    def work():
        path = S + "/project/tool2"
        with open(path, "wb") as f:
            f.write(b"new contents")
        assert open(path, "rb").read() == b"new contents"
        assert os.stat(path).st_mode & 0o7777 == 0o775
    as_user(JOB, work, [2000])


@test
def deleted_open_files():
    def work():
        path = HOME + "/e2e/temp"
        with open(path, "w+b") as f:
            f.write(b"still here")
            f.flush()
            os.unlink(path)
            f.seek(0)
            assert f.read() == b"still here"
    as_user(JOB, work)


@test
def locks_within_the_guest():
    def work():
        with open(HOME + "/e2e/lock", "w") as a, open(HOME + "/e2e/lock", "w") as b:
            fcntl.flock(a, fcntl.LOCK_EX)
            fails([errno.EAGAIN], fcntl.flock, b, fcntl.LOCK_EX | fcntl.LOCK_NB)
    as_user(JOB, work)


@test
def git_works():
    def work():
        os.environ["HOME"] = HOME
        git = "git -c user.name=t -c user.email=t@example.com"
        sh(f"mkdir {HOME}/repo && cd {HOME}/repo && {git} init -q . && seq 1 2000 > f && {git} add f "
           f"&& {git} commit -qm one && seq 1 3000 > f && {git} commit -qam two && {git} gc -q "
           f"&& {git} fsck --strict && {git} clone -q . ../clone && cmp f ../clone/f")
    as_user(JOB, work)


@test
def fio_verifies():
    def work():
        os.mkdir(HOME + "/fio")
        sh(f"fio --name=v --directory={HOME}/fio --size=8m --bsrange=512-256k --rw=randrw --verify=crc32c "
           "--verify_fatal=1 --numjobs=4 --ioengine=psync --fsync=64 --randseed=1 --thread --group_reporting")
    as_user(JOB, work)


@test
def parallel_metadata():
    def work():
        procs = []
        for w in range(4):
            code = (f"import os\nd='{HOME}/par{w}'\nos.mkdir(d)\n"
                    "for i in range(150):\n p=f'{d}/{i}'\n open(p,'w').write(p)\n os.rename(p,p+'r')\n"
                    " assert open(p+'r').read()==p\n os.unlink(p+'r')\nos.rmdir(d)\n")
            procs.append(subprocess.Popen([sys.executable, "-c", code]))
        assert all(p.wait() == 0 for p in procs)
    as_user(JOB, work)


@test
def read_only_volume():
    assert open("/readonly/bob-open/public").read() == "bob's public"
    fails([errno.EROFS], open, "/readonly/alice/x", "w")
    fails([errno.EROFS], os.unlink, "/readonly/alice/by-root")


@test
def losing_a_broker_costs_only_its_mount():
    held = open("/readonly/bob-open/public")
    print("GUEST please kill the read-only broker", flush=True)
    for _ in range(100):
        time.sleep(0.1)
        try:
            os.listdir("/readonly/bob-open")
        except OSError as e:
            assert e.errno == errno.ENOTCONN, e
            break
    else:
        raise AssertionError("still there")
    fails([errno.ENOTCONN], held.read)
    fails([errno.ENOTCONN], os.listdir, "/readonly/alice")
    with open("/scratch/after", "w") as f:
        f.write("fine")
    assert os.listdir(HOME)


failed = 0
for t in TESTS:
    try:
        t()
        print(f"GUEST ok {t.__name__}", flush=True)
    except BaseException:
        failed += 1
        print(f"GUEST FAIL {t.__name__}\n{traceback.format_exc()}", flush=True)
# Left unsynced for the host to check.
as_user(JOB, lambda: open(HOME + "/last-write", "w").write("from the guest"))
print(f"GUEST RESULT {len(TESTS) - failed} passed, {failed} failed", flush=True)
