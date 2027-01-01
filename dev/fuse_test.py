"""What a job can and cannot do in CephFS mounted on its host. Runs as alice, in
the top of the share SHARED, which has been bound there by dev/plugin_test.py."""
import errno, fcntl, mmap, os, signal, sqlite3, stat, subprocess, sys, threading, time

os.chdir(sys.argv[1])
HOME = "alice/fuse"


def fails(want, f, *args):
    try:
        f(*args)
    except OSError as e:
        assert e.errno in want, f"{getattr(f, '__name__', f)}{args}: {e!r}"
        return
    raise AssertionError(f"{getattr(f, '__name__', f)}{args} should have failed")


def test_files():
    data = os.urandom(5_000_001)
    with open("data", "wb") as f:
        f.write(data)
    with open("data", "rb") as f:
        assert f.read() == data
        assert os.pread(f.fileno(), 10, 1_234_567) == data[1_234_567:1_234_577]
    os.truncate("data", 1000)
    with open("data", "ab") as f:
        f.write(b"tail")
    assert open("data", "rb").read() == data[:1000] + b"tail"
    fd = os.open("data", os.O_RDWR | os.O_APPEND)
    os.write(fd, b"!")
    # Once O_APPEND is off, writes go where they are told to.
    fcntl.fcntl(fd, fcntl.F_SETFL, 0)
    os.pwrite(fd, b"T", 1000)
    assert os.pread(fd, 100, 1000) == b"Tail!"
    os.close(fd)
    open("data", "wb").close()
    assert os.stat("data").st_size == 0
    fd = os.open("read-only", os.O_RDWR | os.O_CREAT, 0o444)
    os.write(fd, b"written")
    os.ftruncate(fd, 3)
    os.posix_fallocate(fd, 0, 100)
    os.fsync(fd)
    os.close(fd)
    assert os.stat("read-only").st_size == 100
    fails([errno.EEXIST], os.open, "data", os.O_CREAT | os.O_EXCL)
    fails([errno.EACCES], open, "read-only", "r+")


def test_names():
    open("a", "w").close()
    os.rename("a", "b")
    os.link("b", "hard")
    os.symlink("b", "soft")
    assert (os.stat("soft").st_nlink, os.readlink("soft"), os.stat("b").st_uid) == (2, "b", os.getuid())
    os.chmod("b", 0o640)
    os.utime("b", ns=(1_000_000_005, 2_000_000_007))
    s = os.stat("hard")
    assert (s.st_mode & 0o777, s.st_atime_ns, s.st_mtime_ns) == (0o640, 1_000_000_005, 2_000_000_007)
    os.setxattr("b", "user.k", b"v")
    assert (os.getxattr("hard", "user.k"), os.listxattr("b")) == (b"v", ["user.k"])
    os.removexattr("b", "user.k")
    fails([errno.ENODATA], os.getxattr, "b", "user.k")
    os.umask(0o027)
    open("masked", "w").close()
    os.mkdir("dir")
    assert [os.stat(n).st_mode & 0o777 for n in ("masked", "dir")] == [0o640, 0o750]
    os.umask(0o022)
    os.mkfifo("fifo")
    assert stat.S_ISFIFO(os.stat("fifo").st_mode)
    for kind in (stat.S_IFCHR, stat.S_IFBLK):
        fails([errno.EPERM], os.mknod, "dev", kind | 0o666, os.makedev(1, 3))
    for i in range(1500):
        open(f"dir/{'n' * (i % 200)}{i}", "w").close()
    assert len(os.listdir("dir")) == 1500
    fails([errno.ENOTEMPTY], os.rmdir, "dir")
    fails([errno.ENAMETOOLONG], open, "x" * 300, "w")
    assert os.statvfs(".").f_blocks > 0


def test_permissions():
    top = "../../"
    fails([errno.EACCES], os.listdir, top + "bob")
    fails([errno.EACCES], open, top + "bob/inside/file")
    fails([errno.EACCES], open, top + "bob-open/private")
    fails([errno.EACCES], open, top + "bob-open/public", "r+")
    fails([errno.EACCES], os.mkdir, top + "bob-open/x")
    fails([errno.EPERM], os.chmod, top + "bob-open/public", 0o777)
    fails([errno.EPERM], os.chown, "b", 0, 0)
    assert open(top + "bob-open/public").read() == "bob's public"
    # Through a group that is not her main one.
    with open(top + "project/fuse", "w") as f:
        f.write("x")
    assert os.stat(top + "project/fuse").st_gid == 2000
    os.unlink(top + "project/fuse")
    with open(top + "project/tool3", "wb") as f:
        f.write(b"new contents")
    assert os.stat(top + "project/tool3").st_mode & 0o7777 == 0o775
    os.symlink("/etc/passwd", "out")
    assert open("out").read() == open("/etc/passwd").read(), "links lead where they do elsewhere on the host"


def test_programs():
    with open("script", "w") as f:
        f.write("#!/bin/sh\necho ran\n")
    os.chmod("script", 0o755)
    assert subprocess.run(["./script"], capture_output=True).stdout == b"ran\n"
    subprocess.run(["cp", "/usr/bin/id", "id"], check=True)
    os.chmod("id", 0o6755)
    assert os.stat("id").st_mode & 0o7777 == 0o6755
    assert subprocess.run(["./id", "-u"], capture_output=True).stdout.strip() == str(os.getuid()).encode()


def test_mappings():
    with open("map", "w+b") as f:
        f.truncate(1 << 20)
        with mmap.mmap(f.fileno(), 0) as m:
            m[5000:5005] = b"hello"
    with open("map", "rb") as f:
        f.seek(5000)
        assert f.read(5) == b"hello"
    db = sqlite3.connect("db")
    db.execute("create table t (x)")
    db.executemany("insert into t values (?)", [(i,) for i in range(1000)])
    db.commit()
    assert db.execute("select sum(x) from t").fetchone() == (499500,)


def test_deleted_open_files():
    with open("open", "w+b") as f:
        f.write(b"still here")
        f.flush()
        os.unlink("open")
        f.seek(0)
        assert f.read() == b"still here"


def test_locks():
    with open("lock", "w") as a, open("lock", "w") as b:
        fcntl.flock(a, fcntl.LOCK_EX)
        fails([errno.EAGAIN], fcntl.flock, b, fcntl.LOCK_EX | fcntl.LOCK_NB)


def test_many_at_once():
    failed = []

    def work(w):
        try:
            os.mkdir(f"par{w}")
            for i in range(100):
                p = f"par{w}/{i}"
                with open(p, "w") as f:
                    f.write(p * 1000)
                os.rename(p, p + "r")
                assert open(p + "r").read() == p * 1000
                os.unlink(p + "r")
            os.rmdir(f"par{w}")
        except BaseException as e:
            failed.append(repr(e))
    threads = [threading.Thread(target=work, args=(w,)) for w in range(24)]
    [t.start() for t in threads]
    [t.join() for t in threads]
    assert not failed, failed


def test_signals_while_working():
    ticks = []
    signal.signal(signal.SIGALRM, lambda *_: ticks.append(1))
    signal.setitimer(signal.ITIMER_REAL, 0.001, 0.001)
    try:
        for i in range(300):
            with open("signalled", "wb") as f:
                f.write(b"x" * 200_000)
            assert os.stat("signalled").st_size == 200_000
            assert len(open("signalled", "rb").read()) == 200_000
    finally:
        signal.setitimer(signal.ITIMER_REAL, 0)
    assert len(ticks) > 20, len(ticks)


assert ".cephfs-broker.sock" not in os.listdir(".") and "alice" in os.listdir(".")
os.mkdir(HOME)
os.chdir(HOME)
for name, test in list(globals().items()):
    if name.startswith("test_"):
        test()
        print("  ok", name[5:], flush=True)
