#!/usr/bin/env python3
"""Boot a guest on a share laid out as Kata lays it out, and test inside it.

Needs a running cluster (dev/ceph-start, dev/populate.py).
"""
import glob
import json
import os
import platform
import shutil
import signal
import socket
import stat
import subprocess
import sys
import tempfile
import time

from nfs import Nfs

XATTR = "--xattr" in sys.argv
# The container runs as root, so everything in its volumes is done as root.
ROOT = "--root-container" in sys.argv
# As on a host that does not let the router use a user namespace.
NO_USERNS = "--no-userns" in sys.argv
# The brokers can keep hardly any file open, and have to find them again.
FEW_OPEN = ["--max-open-nodes", "20", "--ceph-option", "client_cache_size=1"] if "--few-open" in sys.argv else []
BIN = os.environ.get("BIN", "/work/target/debug")
HERE = os.path.dirname(os.path.abspath(__file__))
top = tempfile.mkdtemp(prefix="e2e-")
os.chmod(top, 0o755)
share = top + "/shared"
os.mkdir(share)
# Kata needs this too: later mounts must reach the daemon's namespace.
subprocess.run(["mount", "--bind", share, share], check=True)
subprocess.run(["mount", "--make-shared", share], check=True)
cid = "c" * 64
procs = []
nfs = None
if NO_USERNS:
    subprocess.run(["mount", "--bind", "/dev/null", "/proc/kcore"], check=True)


def run(*cmd):
    subprocess.run(cmd, check=True)


def bind(src, name, extra=()):
    dst = f"{share}/{name}"
    os.makedirs(dst)
    run("mount", "--bind", src, dst)
    return dst


def broker(name, *args):
    holder = f"{top}/{name}"
    os.mkdir(holder, 0o755)
    p = subprocess.Popen(
        [BIN + "/cephfs-broker", "--placeholder", holder, *([] if "--root" in args else ["--root", "/shared"]), "--uid", "1001", "--gid", "1001", "--groups", "2000",
         "--id", "admin", "--keyring", "/etc/ceph/ceph.client.admin.keyring", "--fs", "cephfs",
         "--run-as-uid", "990", "--run-as-gid", "990", *FEW_OPEN, *args], stdout=subprocess.PIPE, text=True)
    procs.append(p)
    assert p.stdout.readline() == "READY\n"
    return p, holder


def initramfs():
    """Busybox, the virtiofs modules, and a script that enters the share."""
    kernel = sorted(glob.glob("/boot/vmlinuz-*"))[-1]
    release = kernel.split("vmlinuz-")[1]
    root = top + "/initramfs"
    for d in ("bin", "dev", "proc", "sys", "mnt", "m"):
        os.makedirs(f"{root}/{d}")
    shutil.copy("/bin/busybox", root + "/bin/busybox")
    order = []
    for mod in ("virtio_pci", "virtiofs"):
        out = subprocess.run(["modprobe", "-S", release, "--show-depends", mod], capture_output=True, text=True, check=True)
        for line in out.stdout.splitlines():
            if line.startswith("insmod") and line.split()[1] not in order:
                order.append(line.split()[1])
    load = ""
    for path in order:
        name = os.path.basename(path)
        shutil.copy(path, f"{root}/m/{name}")
        if name.endswith(".xz"):
            run("xz", "-d", f"{root}/m/{name}")
            name = name[:-3]
        load += f"insmod /m/{name}\n"
    with open(root + "/init", "w") as f:
        f.write(f"""#!/bin/busybox sh
/bin/busybox --install -s /bin
export PATH=/bin
mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev
{load}
mount -t virtiofs kataShared /mnt || echo GUEST FAIL mount
r=/mnt/{cid}/rootfs
mount --bind /mnt/{cid}-1111111111111111-scratch $r/scratch
mount --bind /mnt/{cid}-2222222222222222-staging $r/staging
mount --bind /mnt/{cid}-3333333333333333-readonly $r/readonly
mount --bind /mnt/{cid}-4444444444444444-mine $r/mine
mount --bind /mnt/{cid}-5555555555555555-projects $r/projects
mount --bind /mnt/{cid}-6666666666666666-home $r/home
mount --bind /mnt/{cid}-7777777777777777-data $r/data
mount --bind /dev $r/dev; mount --bind /proc $r/proc; mount -t tmpfs tmp $r/tmp
chroot $r /usr/bin/env PATH=/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin python3 /guest_test.py
sync
poweroff -f
""")
    os.chmod(root + "/init", 0o755)
    image = top + "/initramfs.cpio"
    subprocess.run(f"cd {root} && find . | cpio -o -H newc --quiet > {image}", shell=True, check=True)
    return kernel, image


try:
    # The container image: this one, with places to mount volumes.
    rootfs = top + "/rootfs"
    os.mkdir(rootfs)
    for d in ("usr", "etc"):
        run("cp", "-a", f"/{d}", rootfs) if d == "etc" else os.mkdir(f"{rootfs}/{d}")
    for d in ("bin", "sbin", "lib"):
        os.symlink("usr/" + d, f"{rootfs}/{d}")
    if os.path.exists("/lib64"):
        os.symlink("usr/lib64", f"{rootfs}/lib64")
    os.makedirs(rootfs + "/image/dir")
    for name in ("deleted", "replaced", "changed", "dir/file"):
        with open(f"{rootfs}/image/{name}", "w") as f:
            f.write("image")
    for d in ("dev", "proc", "tmp", "scratch", "staging", "readonly", "mine", "projects", "home", "data", "var"):
        os.mkdir(f"{rootfs}/{d}")
    shutil.copy(HERE + "/guest_test.py", rootfs)
    if XATTR:
        open(rootfs + "/xattr", "w").close()
    if ROOT:
        open(rootfs + "/root-container", "w").close()
    # What the guest must not find.
    host_files = [f"{d}/e2e-host-file" for d in ("", "/tmp", "/root", "/var", top)]
    for path in host_files:
        with open(path, "w") as f:
            f.write("host")
    with open(rootfs + "/host-files", "w") as f:
        f.write(" ".join(host_files))
    scratch = top + "/scratch"
    os.mkdir(scratch)
    os.chown(scratch, 1001, 1001)

    nfs = Nfs(top, {"alice": 1001, "bob": 1002})
    # Shared data on a filesystem of the host's, as from a read-only disk image.
    data = top + "/data"
    os.mkdir(data)
    run("mount", "-t", "tmpfs", "-o", "nosuid,nodev", "tmpfs", data)
    for name, uid, mode in (("public", 0, 0o644), ("private", 1002, 0o600), ("group", 1002, 0o640)):
        with open(f"{data}/{name}", "w") as f:
            f.write(name)
        os.chown(f"{data}/{name}", uid, 2000 if name == "group" else uid)
        os.chmod(f"{data}/{name}", mode)
    # Programs that make their user root, and the same where nothing forbids it.
    for d in (data, scratch):
        shutil.copy("/usr/bin/id", d + "/id")
        os.chmod(d + "/id", 0o4755)
    os.mknod(data + "/null", stat.S_IFCHR | 0o666, os.makedev(1, 3))
    os.chmod(data + "/null", 0o666)
    run("mount", "-o", "remount,bind,ro,nosuid,nodev", data)

    rw, holder = broker("staging")
    ro, ro_holder = broker("readonly", "--read-only")
    mine, mine_holder = broker("mine", "--path", "alice")
    projects, projects_holder = broker("projects", "--root", "/projects", "--show", "user+group", "--nosuid", "--noexec")
    # As Docker does it: the image below, and what the container changes above.
    layer = top + "/layer"
    os.mkdir(layer)
    run("mount", "-t", "tmpfs", "tmpfs", layer)
    for d in ("upper", "work", "merged"):
        os.mkdir(f"{layer}/{d}")
    run("mount", "-t", "overlay", "overlay", "-o", f"lowerdir={rootfs},upperdir={layer}/upper,workdir={layer}/work", layer + "/merged")
    bind(layer + "/merged", cid + "/rootfs")
    run("mount", "--bind", "/usr", f"{share}/{cid}/rootfs/usr")
    bind(scratch, cid + "-1111111111111111-scratch")

    sock_path = top + "/vhost.sock"
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(sock_path)
    listener.listen(1)
    fd = listener.fileno()
    # containerd starts Kata, and Kata its daemons, in the container's bundle.
    bundle = f"{top}/bundles/{cid}"
    os.makedirs(bundle)
    user = {"uid": 0, "gid": 0} if ROOT else {"uid": 1001, "gid": 1001, "additionalGids": [1001, 2000]}
    with open(bundle + "/config.json", "w") as f:
        json.dump({"ociVersion": "1.2.0", "process": {"user": user}, "mounts": [{"source": data}]}, f)
    # Kata's arguments, plus its default extra ones and a larger thread pool.
    fsd = subprocess.Popen(
        [BIN + "/virtiofsd-ceph", "--cache=auto", "--shared-dir=" + share, f"--fd={fd}",
         "--thread-pool-size=256", "--announce-submounts", *(["--xattr"] if XATTR else [])], pass_fds=[fd], cwd=bundle)
    procs.append(fsd)
    listener.close()
    time.sleep(1)
    # Volumes arrive after the daemon has entered its sandbox, as in Kata.
    bind(holder, cid + "-2222222222222222-staging")
    bind(ro_holder, cid + "-3333333333333333-readonly")
    bind(mine_holder, cid + "-4444444444444444-mine")
    bind(projects_holder, cid + "-5555555555555555-projects")
    bind(nfs.mnt + "/alice", cid + "-6666666666666666-home")
    # Kata makes a volume read-only this way, which drops its other flags.
    run("mount", "-o", "remount,bind,ro,suid,dev", bind(data, cid + "-7777777777777777-data"))

    kernel, image = initramfs()
    arm = platform.machine() == "aarch64"
    accel = ["-accel", "kvm", "-cpu", "host"] if os.access("/dev/kvm", os.W_OK) else ["-accel", "tcg,thread=multi", "-cpu", "max"]
    if arm and "tcg,thread=multi" in accel:
        accel[-1] = "cortex-a72"
    qemu = subprocess.Popen(
        ["qemu-system-aarch64" if arm else "qemu-system-x86_64", "-M", "virt" if arm else "q35", *accel,
         "-smp", "4", "-m", "1G", "-object", "memory-backend-memfd,id=mem,size=1G,share=on", "-numa", "node,memdev=mem",
         "-kernel", kernel, "-initrd", image, "-append", "console=ttyAMA0 console=ttyS0 quiet panic=-1".replace("console=ttyS0 " if arm else "console=ttyAMA0 ", ""),
         "-chardev", f"socket,id=fs,path={sock_path}", "-device", "vhost-user-fs-pci,chardev=fs,tag=kataShared,queue-size=1024",
         "-nographic", "-no-reboot", "-nic", "none"], stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, text=True, errors="replace")
    procs.append(qemu)
    signal.signal(signal.SIGALRM, lambda *_: qemu.kill())
    signal.alarm(480)
    result = ""
    for line in qemu.stdout:
        print(line, end="", flush=True)
        if "kill the read-only broker" in line:
            ro.kill()
        if "GUEST RESULT" in line:
            result = line
        if "daemons" not in globals() and "GUEST ok job_user_can_work" in line:
            # The guest-facing process: no network, no route to the key.
            daemons = [p for p in glob.glob("/proc/[0-9]*/ns/net")
                       if os.path.basename(os.path.realpath(os.path.dirname(os.path.dirname(p)) + "/exe")) == "virtiofsd-ceph"
                       and os.readlink(p) != os.readlink("/proc/self/ns/net")]
            assert daemons, "virtiofsd-ceph is not in its own network namespace"
            pid = daemons[0].split("/")[2]
            links = subprocess.run(["nsenter", "-t", pid, "-n", "cat", "/proc/net/dev"], capture_output=True, text=True).stdout
            assert not [l for l in links.splitlines()[2:] if not l.strip().startswith(("lo:", "tunl", "sit", "gre", "erspan", "ip_vti", "ip6", "gretap"))], links
            assert not os.path.exists(f"/proc/{pid}/root/etc/ceph")
            own = os.readlink(f"/proc/{pid}/ns/user") != os.readlink("/proc/self/ns/user")
            assert own != NO_USERNS, "user namespace: " + str(own)
            status = [dict(l.split(":", 1) for l in open(p.replace("ns/net", "status")).read().splitlines()) for p in daemons]
            # One only waits for the other, which has chown, dac_override,
            # fowner, fsetid, setgid, and setuid.
            assert sorted(int(s["CapPrm"], 16) for s in status) == [0, 0xdb], status
            assert [s["Seccomp"].strip() for s in status if int(s["CapPrm"], 16)] == ["2"], status
            print("HOST ok router has no network and cannot see the keyring")
    qemu.wait()
    assert " 0 failed" in result, "guest tests failed: " + (result or "no result")
    for name, p in (("virtiofsd-ceph", fsd), ("broker", rw), ("broker of one directory", mine), ("broker of projects", projects)):
        assert p.wait(timeout=30) == 0, f"{name} exited with {p.returncode}"
    print("HOST ok daemons exited by themselves")
    for path in host_files:
        assert open(path).read() == "host", path
    print("HOST ok files outside the share are untouched")
    for name in ("deleted", "replaced", "changed", "dir/file"):
        assert open(f"{rootfs}/image/{name}").read() == "image", name
    assert stat.S_ISCHR(os.lstat(layer + "/upper/image/deleted").st_mode), "no whiteout"
    print("HOST ok the image is untouched")

    made = {n: os.lstat(f"{nfs.export}/alice/{n}") for n in os.listdir(nfs.export + "/alice")}
    assert bool(made) != ROOT, made
    assert all((s.st_uid, s.st_gid) == (1001, 1001) for s in made.values()), made
    print("HOST ok all in the home directory belongs to its user")

    import cephfs
    fs = cephfs.LibCephFS(conffile="/etc/ceph/ceph.conf", auth_id="admin", conf={"keyring": "/etc/ceph/ceph.client.admin.keyring"})
    fs.mount()
    f = fs.open(b"/shared/alice/last-write", "r")
    assert fs.read(f, 0, 100) == b"from the guest"
    assert fs.stat(b"/shared/alice/last-write").st_uid == 1001
    fs.shutdown()
    print("HOST ok unsynced data reached Ceph")
finally:
    for p in procs:
        if p.poll() is None:
            p.kill()
    if nfs:
        subprocess.run(["umount", "-l", f"{share}/{cid}-6666666666666666-home"], stderr=subprocess.DEVNULL)
        nfs.stop()
    subprocess.run(f"grep -o ' {top}[^ ]*' /proc/mounts | sort -r | xargs -r umount -l", shell=True)
