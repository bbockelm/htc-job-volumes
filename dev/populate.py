#!/usr/bin/env python3
"""Lay out the test filesystem as Ceph's admin user."""
import struct

import cephfs

fs = cephfs.LibCephFS(conffile="/etc/ceph/ceph.conf", auth_id="admin",
                      conf={"client_permissions": "false", "client_acl_type": "posix_acl",
                            "keyring": "/etc/ceph/ceph.client.admin.keyring"})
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


def acl(path, user, group, mask, named):
    """Set an ACL with entries for some user IDs besides the owner's."""
    entry = lambda tag, perm, who=0xffffffff: struct.pack("<HHI", tag, perm, who)
    data = struct.pack("<I", 2) + entry(1, user)
    data += b"".join(entry(2, perm, who) for who, perm in named.items())
    data += entry(4, group) + entry(0x10, mask) + entry(0x20, 0)
    fs.setxattr(path, "system.posix_acl_access", data, 0)


def remove(path):
    with fs.opendir(path) as d:
        entries = list(iter(d.readdir, None))
    for e in entries:
        if e.d_name not in (b".", b".."):
            child = path + b"/" + e.d_name
            remove(child) if e.is_dir() else fs.unlink(child)
    fs.rmdir(path)


for old in (b"/projects", b"/staging", b"/shared", b"/outside"):
    try:
        if old == b"/projects":
            fs.rmdir(old + b"/.snap/all")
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
file(b"/shared/bob-open/acl-other", b"for 3333", 0o600, 1002, 2000)
acl(b"/shared/bob-open/acl-other", 6, 0, 6, {3333: 6})
file(b"/shared/bob-open/acl-alice", b"for alice", 0o600, 1002, 1002)
acl(b"/shared/bob-open/acl-alice", 6, 0, 4, {1001: 4})
for name in (b"tool", b"tool2", b"tool3"):
    file(b"/shared/project/" + name, b"#!/bin/sh", 0o6775, 1002, 2000)
file(b"/shared/bob-open/tool", b"#!/bin/sh", 0o6755, 1002, 1002)
# Reachable only through a directory that others may not enter.
directory(b"/shared/bob/inside", 0o755, 1002, 1002)
file(b"/shared/bob/inside/file", b"behind bob's door", 0o644, 1002, 1002)
fs.symlink(b"alice", b"/shared/link")
directory(b"/shared/odd ${HOME} %i", 0o755)
# For alice: her own, her group's, everybody's, and what is closed to her.
directory(b"/projects", 0o777)
for name, mode, uid, gid in ((b"hers", 0o700, 1001, 1001), (b"ours", 0o2770, 0, 2000), (b"open", 0o755, 0, 0),
                             (b"theirs", 0o2770, 0, 3000), (b"pass", 0o2771, 0, 3000), (b"shut", 0o2700, 1002, 2000)):
    directory(b"/projects/" + name, mode, uid, gid)
    file(b"/projects/" + name + b"/file", name, 0o644, uid, gid)
file(b"/projects/note", b"note", 0o666, 1002, 1002)
fs.symlink(b"open", b"/projects/link")
for i in range(300):
    directory(b"/projects/closed-%03d" % i, 0o700, 1002, 1002)
fs.mkdir(b"/projects/.snap/all", 0o755)
for name in (b"/shared/small", b"/shared/tight", b"/shared/limited"):
    directory(name, 0o700, 1001, 1001)
    fs.setxattr(name, "ceph.quota.max_bytes", b"4000000", 0)
directory(b"/shared/drop", 0o2777, 0, 2000)
directory(b"/staging", 0o755)
directory(b"/staging/a", 0o755)
directory(b"/staging/a/alice", 0o700, 1001, 1001)
file(b"/staging/a/alice/input", b"from CephFS", 0o600, 1001, 1001)
directory(b"/outside", 0o777)
file(b"/outside/file", b"outside", 0o666, 1001, 1001)
fs.unmount()
fs.shutdown()
