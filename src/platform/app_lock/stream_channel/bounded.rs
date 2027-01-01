//! A stream socket whose connect, reads and writes each end by a deadline.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::platform::app_lock::unix_common::LOCK_POLL_MS;

/// The time left until `deadline`, or a `TimedOut` error once none is left.
fn remaining(deadline: Instant) -> std::io::Result<Duration> {
    deadline
        .checked_duration_since(Instant::now())
        .filter(|left| !left.is_zero())
        .ok_or_else(|| ErrorKind::TimedOut.into())
}

/// A connection that stays non-blocking for its whole life; every wait is a `poll` on one deadline.
/// macOS refuses a timeout option on a socket whose peer has closed, unread data or not, and still
/// takes the non-blocking mode.
pub(super) struct Bounded(UnixStream);

impl Bounded {
    /// Takes a stream from `accept`, which hands `O_NONBLOCK` down on some platforms only.
    pub(super) fn accepted(stream: UnixStream) -> std::io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self(stream))
    }

    /// Fills `buf` within one `deadline` for all its reads: a timeout per read would let a peer
    /// that sends one byte at a time hold the connection as long as it likes.
    pub(super) fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<()> {
        let mut filled = 0;
        while filled < buf.len() {
            match self.0.read(&mut buf[filled..]) {
                Ok(0) => return Err(ErrorKind::UnexpectedEof.into()),
                Ok(n) => filled += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    wait_for(self.0.as_raw_fd(), libc::POLLIN, deadline)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }

    pub(super) fn write_by(&mut self, bytes: &[u8], deadline: Instant) -> std::io::Result<()> {
        let mut sent = 0;
        while sent < bytes.len() {
            match self.0.write(&bytes[sent..]) {
                Ok(0) => return Err(ErrorKind::WriteZero.into()),
                Ok(n) => sent += n,
                Err(e) if e.kind() == ErrorKind::Interrupted => {}
                Err(e) if e.kind() == ErrorKind::WouldBlock => {
                    wait_for(self.0.as_raw_fd(), libc::POLLOUT, deadline)?;
                }
                Err(e) => return Err(e),
            }
        }
        Ok(())
    }
}

fn os_error() -> std::io::Error {
    std::io::Error::last_os_error()
}

/// Waits until `fd` reports `events`, a hang-up or an error, no later than `deadline`. The call
/// that follows on the descriptor says which.
fn wait_for(fd: RawFd, events: libc::c_short, deadline: Instant) -> std::io::Result<()> {
    loop {
        let left = remaining(deadline)?;
        let mut ready = libc::pollfd {
            fd,
            events,
            revents: 0,
        };
        let millis = libc::c_int::try_from(left.as_millis() + 1).unwrap_or(libc::c_int::MAX);
        // SAFETY: one `pollfd` that lives through the call, and a count of one.
        match unsafe { libc::poll(&mut ready, 1, millis) } {
            0 => return Err(ErrorKind::TimedOut.into()),
            n if n > 0 => return Ok(()),
            _ if os_error().kind() == ErrorKind::Interrupted => {}
            _ => return Err(os_error()),
        }
    }
}

/// Waits until a connect in progress on `fd` is settled, no later than `deadline`.
fn wait_connected(fd: RawFd, deadline: Instant) -> std::io::Result<()> {
    wait_for(fd, libc::POLLOUT, deadline)?;
    let mut failure: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: the option value is a `c_int` and `len` is its size, the shape `SO_ERROR` expects.
    let rc = unsafe {
        libc::getsockopt(
            fd,
            libc::SOL_SOCKET,
            libc::SO_ERROR,
            std::ptr::from_mut(&mut failure).cast(),
            &mut len,
        )
    };
    match (rc, failure) {
        (0, 0) => Ok(()),
        (0, errno) => Err(std::io::Error::from_raw_os_error(errno)),
        _ => Err(os_error()),
    }
}

/// Connects like `UnixStream::connect`, bounded by `deadline`: `std` has no timeout for it, and on
/// Linux a full accept queue blocks a plain connect. The non-blocking connect is retried every
/// `LOCK_POLL_MS`.
pub(super) fn connect_by(path: &Path, deadline: Instant) -> std::io::Result<Bounded> {
    let bytes = path.as_os_str().as_bytes();
    // SAFETY: `sockaddr_un` is plain integers and bytes, valid all zero.
    let mut addr: libc::sockaddr_un = unsafe { std::mem::zeroed() };
    if bytes.len() >= addr.sun_path.len() || bytes.contains(&0) {
        return Err(ErrorKind::InvalidInput.into());
    }
    addr.sun_family = libc::AF_UNIX as libc::sa_family_t;
    for (slot, byte) in addr.sun_path.iter_mut().zip(bytes) {
        *slot = *byte as libc::c_char;
    }
    // SAFETY: plain syscall, its result checked before use.
    let fd = unsafe { libc::socket(libc::AF_UNIX, libc::SOCK_STREAM, 0) };
    if fd < 0 {
        return Err(os_error());
    }
    // SAFETY: `fd` is a descriptor just created and owned by nothing else.
    let socket = unsafe { OwnedFd::from_raw_fd(fd) };
    // SAFETY: `fcntl` on the descriptor owned above.
    if unsafe { libc::fcntl(fd, libc::F_SETFD, libc::FD_CLOEXEC) } < 0 {
        return Err(os_error());
    }
    #[cfg(target_os = "macos")]
    {
        let on: libc::c_int = 1;
        // SAFETY: the option value is a `c_int` of the size passed.
        let rc = unsafe {
            libc::setsockopt(
                fd,
                libc::SOL_SOCKET,
                libc::SO_NOSIGPIPE,
                std::ptr::from_ref(&on).cast(),
                std::mem::size_of::<libc::c_int>() as libc::socklen_t,
            )
        };
        if rc < 0 {
            return Err(os_error());
        }
    }
    let stream = UnixStream::from(socket);
    stream.set_nonblocking(true)?;
    loop {
        // SAFETY: `addr` is a filled `sockaddr_un` that outlives the call, with its own size.
        let rc = unsafe {
            libc::connect(
                fd,
                std::ptr::from_ref(&addr).cast(),
                std::mem::size_of::<libc::sockaddr_un>() as libc::socklen_t,
            )
        };
        if rc == 0 {
            break;
        }
        match os_error().raw_os_error() {
            Some(libc::EINPROGRESS) => {
                wait_connected(fd, deadline)?;
                break;
            }
            Some(libc::EINTR) => {}
            Some(libc::EAGAIN) => {
                remaining(deadline)?;
                std::thread::sleep(Duration::from_millis(LOCK_POLL_MS));
            }
            Some(errno) => return Err(std::io::Error::from_raw_os_error(errno)),
            None => return Err(os_error()),
        }
    }
    Ok(Bounded(stream))
}

#[cfg(test)]
#[path = "../../../../tests/unit/platform/app_lock/stream_channel/bounded.rs"]
mod tests;
