"""An NFS server on this machine that gives root no rights, and a mount of it."""
import os
import subprocess


def run(*cmd):
    subprocess.run(cmd, check=True, stdout=subprocess.DEVNULL)


class Nfs:
    """Exports `top`/export, where `users` maps names of home directories to IDs."""

    def __init__(self, top, users):
        self.export, self.mnt, self.mounted = top + "/export", top + "/nfs", False
        os.mkdir(self.export)
        os.mkdir(self.mnt)
        # The container's own root cannot be exported.
        run("mount", "-t", "tmpfs", "tmpfs", self.export)
        for name, uid in users.items():
            os.mkdir(f"{self.export}/{name}", 0o700)
            os.chown(f"{self.export}/{name}", uid, uid)
        if not os.path.exists("/proc/fs/nfsd/threads"):
            run("mount", "-t", "nfsd", "nfsd", "/proc/fs/nfsd")
        os.makedirs("/run/rpc_pipefs", exist_ok=True)
        open("/var/lib/nfs/etab", "a").close()
        self.mountd = subprocess.Popen(["rpc.mountd", "-F", "-N", "2", "-N", "3"], stderr=subprocess.DEVNULL)
        run("exportfs", "-o", "rw,root_squash,no_subtree_check,fsid=0,insecure", "127.0.0.1:" + self.export)
        # How long it waits for clients from before a restart: normally 90 seconds.
        for name in ("nfsv4leasetime", "nfsv4gracetime"):
            with open("/proc/fs/nfsd/" + name, "w") as f:
                f.write("10")
        run("rpc.nfsd", "-N", "3", "-V", "4.2", "--no-udp", "8")
        # Soft, so that nothing can hang once the server is gone.
        run("mount", "-t", "nfs4", "-o", "vers=4.2,nosuid,soft,timeo=100,retrans=2", "127.0.0.1:/", self.mnt)
        self.mounted = True

    def stop(self):
        if self.mounted:
            subprocess.run(["umount", "-f", "-l", self.mnt])
        subprocess.run(["rpc.nfsd", "0"])
        subprocess.run(["exportfs", "-ua"])
        self.mountd.kill()
