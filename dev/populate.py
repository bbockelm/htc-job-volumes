#!/usr/bin/env python3
"""Lay out the test filesystem as Ceph's admin user."""
import cephfs

fs = cephfs.LibCephFS(conffile="/etc/ceph/ceph.conf", auth_id="admin",
                      conf={"client_permissions": "false", "keyring": "/etc/ceph/ceph.client.admin.keyring"})
fs.mount()


def directory(path, mode, uid=0, gid=0):
    fs.mkdir(path, 0o700)
    fs.chown(path, uid, gid)
    fs.chmod(path, mode)


def file(path, data, mode, uid, gid):
    fd = fs.open(path, "w", 0o600)
    fs.write(fd, data, 0)
    fs.close(fd)
    fs.chown(path, uid, gid)
    fs.chmod(path, mode)


def remove(path):
    with fs.opendir(path) as d:
        entries = list(iter(d.readdir, None))
    for e in entries:
        if e.d_name not in (b".", b".."):
            child = path + b"/" + e.d_name
            remove(child) if e.is_dir() else fs.unlink(child)
    fs.rmdir(path)


for old in (b"/shared", b"/outside"):
    try:
        remove(old)
    except cephfs.ObjectNotFound:
        pass
directory(b"/shared", 0o755)
directory(b"/shared/alice", 0o700, 1001, 1001)
directory(b"/shared/bob", 0o700, 1002, 1002)
directory(b"/shared/bob-open", 0o755, 1002, 1002)
directory(b"/shared/project", 0o2770, 0, 2000)
file(b"/shared/bob/secret", b"bob's secret", 0o600, 1002, 1002)
file(b"/shared/bob-open/private", b"bob's private", 0o600, 1002, 1002)
file(b"/shared/bob-open/public", b"bob's public", 0o644, 1002, 1002)
directory(b"/outside", 0o777)
file(b"/outside/file", b"outside", 0o666, 1001, 1001)
fs.unmount()
fs.shutdown()
