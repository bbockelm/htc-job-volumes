#!/usr/bin/env python3
"""Run virtiofsd-ceph as the job's user, as a launcher for ordinary VMs would.

The launcher opens the shared directory as that user and starts the router in it.
Needs a running cluster (dev/ceph-start, dev/populate.py). One guest has a share
for each way of naming the job's user in the guest.
"""
import glob
import os
import platform
import shutil
import signal
import socket
import subprocess
import tempfile
import time

BIN = os.environ.get("BIN", "/work/target/debug")
U, GUEST = 1001, 2500
top = tempfile.mkdtemp(prefix="user-router-")
os.chmod(top, 0o755)
procs, shares = [], []

# The guest's user GUEST is the job's user, and everybody else only acts as it.
RULES = [f"--translate-{kind}={rule}" for kind in ("uid", "gid") for rule in
         (f"squash-guest:0:{U}:{GUEST}", f"map:{GUEST}:{U}:1", f"squash-guest:{GUEST + 1}:{U}:{2**32 - GUEST - 2}")]
# The guest's root is the job's user.
ROOT = [f"--uid-map=:0:{U}:1:", f"--gid-map=:0:{U}:1:"]


def broker(holder):
    os.mkdir(holder, 0o755)
    p = subprocess.Popen(
        [BIN + "/cephfs-broker", "--placeholder", holder, "--root", "/shared", "--uid", str(U), "--gid", str(U), "--groups", "2000",
         "--id", "admin", "--keyring", "/etc/ceph/ceph.client.admin.keyring", "--fs", "cephfs",
         "--run-as-uid", "990", "--run-as-gid", "990", "--peer-uid", str(U)], stdout=subprocess.PIPE, text=True)
    procs.append(p)
    assert p.stdout.readline() == "READY\n"
    for path in (holder, holder + "/.cephfs-broker.sock"):
        assert os.lstat(path).st_uid == U, path


def share(tag, *args):
    where = f"{top}/{tag}"
    os.mkdir(where)
    with open(where + "/plain", "w") as f:
        f.write("plain")
    for path in (where, where + "/plain"):
        os.chown(path, U, U)
    broker(where + "/ceph")
    sock = f"{top}/{tag}.sock"
    listener = socket.socket(socket.AF_UNIX)
    listener.bind(sock)
    listener.listen(1)
    fd = listener.fileno()

    def become():
        os.setgroups([U])
        os.setresgid(U, U, U)
        os.setresuid(U, U, U)
        os.chdir(where)
    procs.append(subprocess.Popen([BIN + "/virtiofsd-ceph", f"--fd={fd}", "--shared-dir=.", "--sandbox=namespace", *args],
                                  pass_fds=[fd], preexec_fn=become))
    listener.close()
    shares.append((tag, sock))


GUEST_TEST = """
mode() { stat -c '%u:%g' "$1"; }
is() { if [ "$2" = "$3" ]; then echo "GUEST ok $1"; else echo "GUEST FAIL $1: wanted '$2', got '$3'"; fi; }
as() { user=$1; shift; su $user -c "$*" >/dev/null 2>&1 && echo yes || echo no; }
for t in rules rules-ro; do
  C=/$t/ceph
  is "$t: the job's files belong to the guest's user, as in plain directories" "2500:2500 2500:2500" "$(mode $C/alice) $(mode /$t/plain)"
  is "$t: others' files belong to nobody" "65534:65534 65534:65534" "$(mode $C/bob) $(mode $C)"
  is "$t: the user enters a private directory" yes "$(as guest ls $C/alice)"
  is "$t: the user is kept out of others'" no "$(as guest cat $C/bob/secret)"
  is "$t: so is root" no "$(as root cat $C/bob/secret)"
  is "$t: another user is kept out of the job's" no "$(as other ls $C/alice)"
done
C=/rules/ceph
for u in guest root; do
  is "$u can write" yes "$(as $u "echo $u > $C/alice/by-$u && mkdir $C/alice/dir-$u")"
  is "$u's files are the job's" "2500:2500" "$(mode $C/alice/by-$u)"
done
is "root can give a file to the user" yes "$(as root chown 2500:2500 $C/alice/by-root)"
is "the user can change a mode" yes "$(as guest chmod 600 $C/alice/by-guest)"
is "read-only" no "$(as root touch /rules-ro/ceph/alice/new)"
is "the job's other groups look like the user's" "65534:2500" "$(mode $C/project)"
for u in guest root; do
  is "a directory open to one of them: $u" yes "$(as $u "ls $C/project && echo x > $C/project/by-$u")"
done
is "a directory open to one of them: another user" no "$(as other ls $C/project)"
is "a directory open to one of them: another user writes" no "$(as other "echo x > $C/project/by-other")"
is "copying the owner changes nothing" yes "$(as guest chown 2500:2500 $C/project/by-guest)"
C=/root/ceph
is "the job's files belong to root" "0:0 0:0" "$(mode $C/alice) $(mode /root/plain)"
is "root works as the job" yes "$(as root "echo x > $C/alice/as-root && chown 0:0 $C/alice/as-root")"
is "others have no name there" no "$(as root chown 1001 $C/alice/as-root)"
"""


def initramfs():
    kernel = sorted(glob.glob("/boot/vmlinuz-*"))[-1]
    root = top + "/initramfs"
    for d in ("bin", "dev", "proc", "sys", "etc", "m"):
        os.makedirs(f"{root}/{d}")
    shutil.copy("/bin/busybox", root + "/bin/busybox")
    with open(root + "/etc/passwd", "w") as f:
        for name, uid in (("root", 0), ("guest", GUEST), ("other", 3000)):
            f.write(f"{name}:x:{uid}:{uid}::/:/bin/sh\n")
    load = []
    for mod in ("virtio_pci", "virtiofs"):
        out = subprocess.run(["modprobe", "-S", kernel.split("vmlinuz-")[1], "--show-depends", mod],
                             capture_output=True, text=True, check=True).stdout
        for path in [line.split()[1] for line in out.splitlines() if line.startswith("insmod")]:
            name = os.path.basename(path)
            shutil.copy(path, f"{root}/m/{name}")
            if name.endswith(".xz"):
                subprocess.run(["xz", "-df", f"{root}/m/{name}"], check=True)
                name = name[:-3]
            if f"insmod /m/{name}" not in load:
                load.append(f"insmod /m/{name}")
    mounts = [f"mkdir -p /{t}; mount -t virtiofs {t} /{t} || echo GUEST FAIL mount {t}" for t, _ in shares]
    with open(root + "/init", "w") as f:
        f.write("\n".join(["#!/bin/busybox sh", "/bin/busybox --install -s /bin", "export PATH=/bin",
                           "mount -t proc proc /proc; mount -t sysfs sys /sys; mount -t devtmpfs dev /dev",
                           *load, *mounts, GUEST_TEST, "echo GUEST DONE; sync; poweroff -f", ""]))
    os.chmod(root + "/init", 0o755)
    subprocess.run(f"cd {root} && find . | cpio -o -H newc --quiet > {root}.cpio", shell=True, check=True)
    return kernel, root + ".cpio"


try:
    share("rules", *RULES)
    share("rules-ro", *RULES, "--readonly")
    share("root", *ROOT)
    time.sleep(1)
    kernel, image = initramfs()
    arm = platform.machine() == "aarch64"
    kvm = os.access("/dev/kvm", os.W_OK)
    accel = ["-accel", "kvm", "-cpu", "host"] if kvm else ["-accel", "tcg,thread=multi", "-cpu", "cortex-a72" if arm else "max"]
    devices = []
    for tag, sock in shares:
        devices += ["-chardev", f"socket,id=c-{tag},path={sock}",
                    "-device", f"vhost-user-fs-pci,chardev=c-{tag},tag={tag},queue-size=1024"]
    qemu = subprocess.Popen(
        ["qemu-system-aarch64" if arm else "qemu-system-x86_64", "-M", "virt" if arm else "q35", *accel, "-smp", "2", "-m", "1G",
         "-object", "memory-backend-memfd,id=mem,size=1G,share=on", "-numa", "node,memdev=mem", "-kernel", kernel, "-initrd", image,
         "-append", f"console={'ttyAMA0' if arm else 'ttyS0'} quiet panic=-1", *devices, "-nographic", "-no-reboot", "-nic", "none"],
        stdout=subprocess.PIPE, stderr=subprocess.STDOUT, stdin=subprocess.DEVNULL, text=True, errors="replace")
    procs.append(qemu)
    signal.signal(signal.SIGALRM, lambda *_: qemu.kill())
    signal.alarm(240)
    said = ""
    for line in qemu.stdout:
        print(line, end="", flush=True)
        said += line
    assert "GUEST DONE" in said and "GUEST FAIL" not in said, "guest tests failed"

    import cephfs
    fs = cephfs.LibCephFS(conffile="/etc/ceph/ceph.conf", auth_id="admin", conf={"keyring": "/etc/ceph/ceph.client.admin.keyring"})
    fs.mount()
    for name in (b"by-guest", b"by-root", b"dir-guest", b"dir-root", b"as-root"):
        s = fs.stat(b"/shared/alice/" + name)
        assert (s.st_uid, s.st_gid) == (U, U), (name, s)
    for name in (b"by-guest", b"by-root"):
        s = fs.stat(b"/shared/project/" + name)
        assert (s.st_uid, s.st_gid) == (U, 2000), (name, s)
    fs.shutdown()
    print("HOST ok files in Ceph belong to the job's user")
finally:
    for p in procs:
        if p.poll() is None:
            p.kill()
