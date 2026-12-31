//! Protocol between the guest-facing router and the per-job CephFS broker.
//!
//! The router is assumed to be compromisable by the guest. No request carries
//! a caller identity, a path, or a Ceph inode number: identity and root are
//! fixed when the broker starts, and nodes and handles are broker-issued ids.
//!
//! Each lane is a SEQPACKET socket carrying one request and one reply at a
//! time. File data travels through a sealed memfd, one per lane.
//!
//! Data being written starts at offset 0. Data that was read ends at the end of
//! the memfd: virtiofsd's copy into the guest does not trim its last buffer to
//! the length asked for, so only end-of-file stops it in the right place.

pub mod client;
pub mod sock;

use serde::{Deserialize, Serialize};

pub const VERSION: u32 = 4;
/// Name of the broker's socket inside the placeholder directory.
pub const SOCKET_NAME: &str = ".cephfs-broker.sock";
/// Shared buffer per lane; matches virtiofsd's largest read or write.
pub const LANE_BUF: usize = 1 << 20;
/// Largest encoded message in either direction.
pub const MAX_MSG: usize = 160 * 1024;
/// Largest xattr value or list, as in Linux.
pub const MAX_XATTR: usize = 64 * 1024;
/// Largest directory listing chunk, counted in FUSE dirent bytes.
pub const MAX_READDIR: u32 = 64 * 1024;
/// Each lane passes two descriptors, and one message can carry 253.
pub const MAX_LANES: usize = 64;
pub const ROOT_NODE: u64 = 1;

pub const SET_MODE: u32 = 1 << 0;
pub const SET_UID: u32 = 1 << 1;
pub const SET_GID: u32 = 1 << 2;
pub const SET_SIZE: u32 = 1 << 3;
pub const SET_ATIME: u32 = 1 << 4;
pub const SET_MTIME: u32 = 1 << 5;
pub const SET_ATIME_NOW: u32 = 1 << 6;
pub const SET_MTIME_NOW: u32 = 1 << 7;
pub const SET_CTIME: u32 = 1 << 8;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Hello {
    pub version: u32,
    pub lanes: u32,
    /// How long the guest may cache names and attributes.
    pub cache_timeout_ms: u32,
    /// Bypass the guest page cache.
    pub direct_io: bool,
    /// The group that the job's files get, and the others the job is in.
    pub gid: u32,
    pub groups: Vec<u32>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct Time {
    pub sec: i64,
    pub nsec: u32,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
}

/// `uid` and `gid` are the requested new ownership, not the caller.
#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct SetAttr {
    pub valid: u32,
    pub mode: u32,
    pub uid: u32,
    pub gid: u32,
    pub size: u64,
    pub atime: Time,
    pub mtime: Time,
    pub ctime: Time,
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub struct Dirent {
    pub ino: u64,
    pub off: u64,
    pub kind: u32,
    pub name: Vec<u8>,
}

#[derive(Serialize, Deserialize, Debug, Clone, Copy, Default, PartialEq)]
pub struct Statfs {
    pub bsize: u64,
    pub frsize: u64,
    pub blocks: u64,
    pub bfree: u64,
    pub bavail: u64,
    pub files: u64,
    pub ffree: u64,
    pub namemax: u64,
}

type Name = Vec<u8>;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Request {
    /// Drop every node and handle: the guest started a new FUSE session.
    Reset,
    Lookup { parent: u64, name: Name },
    Forget { nodes: Vec<(u64, u64)> },
    Getattr { node: u64 },
    /// `fh` is the open file the change was made through, if any.
    Setattr { node: u64, set: SetAttr, fh: Option<u64> },
    Readlink { node: u64 },
    Symlink { parent: u64, name: Name, target: Vec<u8> },
    Mknod { parent: u64, name: Name, mode: u32 },
    Mkdir { parent: u64, name: Name, mode: u32 },
    Unlink { parent: u64, name: Name },
    Rmdir { parent: u64, name: Name },
    Rename { parent: u64, name: Name, newparent: u64, newname: Name },
    Link { node: u64, newparent: u64, newname: Name },
    Open { node: u64, flags: u32 },
    Create { parent: u64, name: Name, mode: u32, flags: u32 },
    /// The data is left at the end of the lane's buffer.
    Read { fh: u64, off: u64, len: u32 },
    /// The data is taken from the start of the lane's buffer. To append, the
    /// broker finds the end of the file itself and `off` is ignored. `delayed`
    /// says that the guest kernel writes this back on its own, so that no
    /// program waits for the outcome.
    Write { fh: u64, off: u64, len: u32, append: bool, delayed: bool },
    /// Report writes that failed after they were accepted.
    Flush { fh: u64 },
    Fsync { fh: u64, datasync: bool },
    Fallocate { fh: u64, mode: u32, off: u64, len: u64 },
    Lseek { fh: u64, off: u64, whence: u32 },
    Release { fh: u64 },
    Opendir { node: u64 },
    Readdir { fh: u64, off: u64, max: u32 },
    Statfs { node: u64 },
    Getxattr { node: u64, name: Name, size: u32 },
    Listxattr { node: u64, size: u32 },
    Setxattr { node: u64, name: Name, value: Vec<u8>, flags: u32 },
    Removexattr { node: u64, name: Name },
    Syncfs,
}

/// Like the mount flags of the same names. The guest cannot be given those for a
/// single volume, so it is shown files that have nothing for them to forbid.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct MountFlags {
    pub nosuid: bool,
    pub nodev: bool,
    pub noexec: bool,
}

const FILE_TYPE: u32 = 0o170000;
const REGULAR: u32 = 0o100000;
const EXEC: u32 = 0o111;

impl MountFlags {
    /// The mode to show for a file. A directory's bits mean other things.
    pub fn mode(self, mode: u32) -> u32 {
        if mode & FILE_TYPE != REGULAR {
            return mode;
        }
        mode & !(if self.nosuid { 0o6000 } else { 0 }) & !(if self.noexec { EXEC } else { 0 })
    }

    pub fn rdev(self, rdev: u32) -> u32 {
        if self.nodev { 0 } else { rdev }
    }

    /// The mode to set when the guest asks for `wanted` and the file has `now`.
    /// Programs work from the mode they see, so they would take away execute
    /// permission without meaning to. It stays for those who can still read.
    pub fn wanted(self, now: u32, wanted: u32) -> u32 {
        if self.noexec && now & FILE_TYPE == REGULAR {
            wanted | (now & EXEC & (wanted >> 2))
        } else {
            wanted
        }
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
pub enum Reply {
    Ok,
    Err(i32),
    Entry { node: u64, attr: Attr },
    Created { node: u64, attr: Attr, fh: u64 },
    Attr(Attr),
    Handle(u64),
    Count(u64),
    Bytes(Vec<u8>),
    Dirents(Vec<Dirent>),
    Statfs(Statfs),
}

/// Space one entry takes in a FUSE readdir reply.
pub fn dirent_size(name_len: usize) -> u32 {
    ((24 + name_len + 7) & !7) as u32
}

#[cfg(test)]
mod flag_tests {
    use super::MountFlags;

    #[test]
    fn flags_hide_what_they_forbid() {
        let none = MountFlags::default();
        let nosuid = MountFlags { nosuid: true, ..none };
        let noexec = MountFlags { noexec: true, ..none };
        assert_eq!(none.mode(0o106755), 0o106755);
        assert_eq!((nosuid.mode(0o106755), noexec.mode(0o106755)), (0o100755, 0o106644));
        // Directories need theirs.
        assert_eq!((nosuid.mode(0o42775), noexec.mode(0o42775)), (0o42775, 0o42775));
        assert_eq!((none.rdev(5), MountFlags { nodev: true, ..none }.rdev(5)), (5, 0));
        // chmod g+w, chmod 600, chmod +x
        for (now, wanted, set) in [(0o100755, 0o664, 0o775), (0o100755, 0o600, 0o700), (0o100644, 0o755, 0o755)] {
            assert_eq!(noexec.wanted(now, wanted), set, "{now:o} {wanted:o}");
            assert_eq!(nosuid.wanted(now, wanted), wanted);
        }
    }
}
