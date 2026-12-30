//! Router side of the protocol: a pool of lanes to one broker.

use std::fs::File;
use std::io::{self, Error};
use std::os::fd::OwnedFd;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

use crate::sock::{invalid, recv, send};
use crate::{Hello, Reply, Request, LANE_BUF, MAX_LANES, MAX_MSG, VERSION};

struct Lane {
    sock: OwnedFd,
    shared: File,
    buf: Vec<u8>,
}

pub struct Client {
    pub hello: Hello,
    free: Mutex<Vec<Lane>>,
    ready: Condvar,
    dead: AtomicBool,
    // The broker shuts down when this closes.
    _control: OwnedFd,
}

/// Where `n` bytes that were just read start in the shared buffer.
pub fn read_offset(n: usize) -> u64 {
    (LANE_BUF - n) as u64
}

/// A lane held for one or more calls, together with its shared buffer.
pub struct Held<'a> {
    client: &'a Client,
    lane: Option<Lane>,
}

fn gone() -> Error {
    Error::from_raw_os_error(libc::ENOTCONN)
}

impl Client {
    pub fn new(control: OwnedFd) -> io::Result<Self> {
        let mut buf = vec![0; MAX_MSG];
        let (hello, fds) = recv::<Hello>(&control, &mut buf, true)?.ok_or_else(gone)?;
        let lanes = hello.lanes as usize;
        if hello.version != VERSION {
            return Err(invalid("broker speaks a different protocol version"));
        }
        if lanes == 0 || lanes > MAX_LANES || fds.len() != 2 * lanes {
            return Err(invalid("bad greeting from broker"));
        }
        let mut free = Vec::with_capacity(lanes);
        let mut fds = fds.into_iter();
        while let (Some(sock), Some(shared)) = (fds.next(), fds.next()) {
            free.push(Lane { sock, shared: shared.into(), buf: vec![0; MAX_MSG] });
        }
        Ok(Client {
            hello,
            free: Mutex::new(free),
            ready: Condvar::new(),
            dead: AtomicBool::new(false),
            _control: control,
        })
    }

    pub fn hold(&self) -> Held<'_> {
        let mut free = self.free.lock().unwrap();
        loop {
            if let Some(lane) = free.pop() {
                return Held { client: self, lane: Some(lane) };
            }
            free = self.ready.wait(free).unwrap();
        }
    }

    pub fn call(&self, req: &Request) -> io::Result<Reply> {
        self.hold().call(req)
    }
}

impl Held<'_> {
    pub fn shared(&self) -> &File {
        &self.lane.as_ref().unwrap().shared
    }

    pub fn call(&mut self, req: &Request) -> io::Result<Reply> {
        if self.client.dead.load(Ordering::Relaxed) {
            return Err(gone());
        }
        let lane = self.lane.as_mut().unwrap();
        let reply = send(&lane.sock, req, &[])
            .and_then(|()| recv::<Reply>(&lane.sock, &mut lane.buf, false));
        match reply {
            Ok(Some((Reply::Err(errno), _))) => Err(Error::from_raw_os_error(errno)),
            Ok(Some((reply, _))) => Ok(reply),
            // Nothing was sent, so the lane is still in step.
            Err(e) if e.raw_os_error() == Some(libc::EMSGSIZE) => Err(e),
            _ => {
                self.client.dead.store(true, Ordering::Relaxed);
                Err(gone())
            }
        }
    }
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.client.free.lock().unwrap().push(self.lane.take().unwrap());
        self.client.ready.notify_one();
    }
}
