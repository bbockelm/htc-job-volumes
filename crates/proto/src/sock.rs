//! SEQPACKET sockets with file descriptor passing.

use serde::{de::DeserializeOwned, Serialize};
use std::io::{self, Error};
use std::mem;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};

use crate::{MAX_LANES, MAX_MSG};

fn check(ret: libc::c_int) -> io::Result<libc::c_int> {
    if ret < 0 {
        Err(Error::last_os_error())
    } else {
        Ok(ret)
    }
}

pub fn invalid(msg: &str) -> Error {
    Error::new(io::ErrorKind::InvalidData, msg)
}

pub fn seqpacket() -> io::Result<OwnedFd> {
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    let fd = check(unsafe { libc::socket(libc::AF_UNIX, kind, 0) })?;
    Ok(unsafe { OwnedFd::from_raw_fd(fd) })
}

pub fn pair() -> io::Result<(OwnedFd, OwnedFd)> {
    let mut fds = [0; 2];
    let kind = libc::SOCK_SEQPACKET | libc::SOCK_CLOEXEC;
    check(unsafe { libc::socketpair(libc::AF_UNIX, kind, 0, fds.as_mut_ptr()) })?;
    Ok(unsafe { (OwnedFd::from_raw_fd(fds[0]), OwnedFd::from_raw_fd(fds[1])) })
}

pub fn address(path: &[u8]) -> io::Result<(libc::sockaddr_un, libc::socklen_t)> {
    let mut addr: libc::sockaddr_un = unsafe { mem::zeroed() };
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    if path.is_empty() || path.len() >= addr.sun_path.len() || path.contains(&0) {
        return Err(Error::from_raw_os_error(libc::ENAMETOOLONG));
    }
    for (dst, src) in addr.sun_path.iter_mut().zip(path) {
        *dst = *src as libc::c_char;
    }
    Ok((addr, mem::size_of::<libc::sockaddr_un>() as libc::socklen_t))
}

pub fn connect(path: &[u8]) -> io::Result<OwnedFd> {
    let fd = seqpacket()?;
    let (addr, len) = address(path)?;
    check(unsafe { libc::connect(fd.as_raw_fd(), (&addr as *const libc::sockaddr_un).cast(), len) })?;
    Ok(fd)
}

/// Room for a control message holding `n` descriptors, suitably aligned.
fn control(n: usize) -> Vec<u64> {
    let bytes = unsafe { libc::CMSG_SPACE((n * mem::size_of::<RawFd>()) as u32) } as usize;
    vec![0u64; bytes.div_ceil(8)]
}

pub fn send<T: Serialize>(fd: &OwnedFd, msg: &T, fds: &[RawFd]) -> io::Result<()> {
    let mut data = postcard::to_stdvec(msg).map_err(|_| invalid("cannot encode message"))?;
    if data.len() > MAX_MSG {
        return Err(Error::from_raw_os_error(libc::EMSGSIZE));
    }
    let mut iov = libc::iovec { iov_base: data.as_mut_ptr().cast(), iov_len: data.len() };
    let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    let mut ctl = control(fds.len());
    if !fds.is_empty() {
        hdr.msg_control = ctl.as_mut_ptr().cast();
        // Safe: `ctl` has room for exactly this many descriptors.
        unsafe {
            hdr.msg_controllen = libc::CMSG_SPACE(mem::size_of_val(fds) as u32) as _;
            let c = libc::CMSG_FIRSTHDR(&hdr);
            (*c).cmsg_level = libc::SOL_SOCKET;
            (*c).cmsg_type = libc::SCM_RIGHTS;
            (*c).cmsg_len = libc::CMSG_LEN(mem::size_of_val(fds) as u32) as _;
            std::ptr::copy_nonoverlapping(fds.as_ptr(), libc::CMSG_DATA(c).cast(), fds.len());
        }
    }
    loop {
        let n = unsafe { libc::sendmsg(fd.as_raw_fd(), &hdr, libc::MSG_NOSIGNAL) };
        if n >= 0 {
            return Ok(());
        }
        let e = Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// Receive one message; `None` when the peer has gone.
pub fn recv<T: DeserializeOwned>(
    fd: &OwnedFd,
    buf: &mut [u8],
    want_fds: bool,
) -> io::Result<Option<(T, Vec<OwnedFd>)>> {
    let mut iov = libc::iovec { iov_base: buf.as_mut_ptr().cast(), iov_len: buf.len() };
    let mut ctl = control(2 * MAX_LANES);
    let mut hdr: libc::msghdr = unsafe { mem::zeroed() };
    hdr.msg_iov = &mut iov;
    hdr.msg_iovlen = 1;
    if want_fds {
        hdr.msg_control = ctl.as_mut_ptr().cast();
        hdr.msg_controllen = (ctl.len() * 8) as _;
    }
    let n = loop {
        let n = unsafe { libc::recvmsg(fd.as_raw_fd(), &mut hdr, libc::MSG_CMSG_CLOEXEC) };
        if n >= 0 {
            break n as usize;
        }
        let e = Error::last_os_error();
        match e.kind() {
            io::ErrorKind::Interrupted => continue,
            io::ErrorKind::ConnectionReset => return Ok(None),
            _ => return Err(e),
        }
    };
    let mut fds = Vec::new();
    if want_fds {
        // Safe: the kernel filled in the control buffer we supplied.
        unsafe {
            let mut c = libc::CMSG_FIRSTHDR(&hdr);
            while !c.is_null() {
                if (*c).cmsg_level == libc::SOL_SOCKET && (*c).cmsg_type == libc::SCM_RIGHTS {
                    let bytes = (*c).cmsg_len as usize - libc::CMSG_LEN(0) as usize;
                    let data: *const RawFd = libc::CMSG_DATA(c).cast();
                    for i in 0..bytes / mem::size_of::<RawFd>() {
                        fds.push(OwnedFd::from_raw_fd(data.add(i).read_unaligned()));
                    }
                }
                c = libc::CMSG_NXTHDR(&hdr, c);
            }
        }
    }
    if n == 0 {
        return Ok(None);
    }
    if hdr.msg_flags & libc::MSG_TRUNC != 0 || (want_fds && hdr.msg_flags & libc::MSG_CTRUNC != 0) {
        return Err(invalid("message too large"));
    }
    match postcard::take_from_bytes::<T>(&buf[..n]) {
        Ok((msg, [])) => Ok(Some((msg, fds))),
        _ => Err(invalid("malformed message")),
    }
}
