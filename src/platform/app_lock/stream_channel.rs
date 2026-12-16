//! The channel a second launch hands its link or focus request to: an AF_UNIX stream socket,
//! one message per connection and one byte back (`1` taken, `2` the holder is closing).
//! A datagram carries no answer, and the `2` is what sends a launch to wait for the lock.

use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::unix_common::{FOCUS_SIGNAL, LOCK_POLL_MS, Sender, classify, own_uid, refuse};
use super::{Attempt, CLOSE_WAIT_MS, Focus, HandOff, MAX_LINK};

const TAG_FOCUS: u8 = b'F';
const TAG_LINK: u8 = b'L';
const ACK_TAKEN: u8 = 1;
const ACK_CLOSING: u8 = 2;

/// The account behind the other end of a connection: `getpeereid` on macOS, the caller's own
/// uid in a test, where one account cannot produce another's.
pub(super) type PeerUid = fn(&UnixStream) -> std::io::Result<u32>;

/// Where a message the holder took goes: the running instance in production, a test's own
/// receiver otherwise.
pub(super) type Out = Arc<dyn Fn(&[u8]) + Send + Sync>;

pub(super) struct Wiring {
    pub(super) peer: PeerUid,
    pub(super) out: Out,
}

/// What turns the channel away: a flag the service reads before it takes a message, and a gate it
/// holds around that read, the delivery and the answer.
pub(super) struct Closer {
    closing: AtomicBool,
    gate: Mutex<()>,
}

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
struct Bounded(UnixStream);

impl Bounded {
    /// Takes a stream from `accept`, which hands `O_NONBLOCK` down on some platforms only.
    fn accepted(stream: UnixStream) -> std::io::Result<Self> {
        stream.set_nonblocking(true)?;
        Ok(Self(stream))
    }

    /// Fills `buf` within one `deadline` for all its reads: a timeout per read would let a peer
    /// that sends one byte at a time hold the connection as long as it likes.
    fn read_by(&mut self, buf: &mut [u8], deadline: Instant) -> std::io::Result<()> {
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

    fn write_by(&mut self, bytes: &[u8], deadline: Instant) -> std::io::Result<()> {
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
fn connect_by(path: &Path, deadline: Instant) -> std::io::Result<Bounded> {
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

enum Frame {
    Focus,
    Link(Vec<u8>),
}

/// One message: either `F`, or `L` followed by a big-endian length of 1 to `MAX_LINK` and that
/// many bytes.
fn read_frame(stream: &mut Bounded, deadline: Instant) -> std::io::Result<Frame> {
    let mut tag = [0u8; 1];
    stream.read_by(&mut tag, deadline)?;
    match tag[0] {
        TAG_FOCUS => Ok(Frame::Focus),
        TAG_LINK => {
            let mut len = [0u8; 2];
            stream.read_by(&mut len, deadline)?;
            let len = usize::from(u16::from_be_bytes(len));
            if len == 0 || len > MAX_LINK {
                return Err(ErrorKind::InvalidData.into());
            }
            let mut url = vec![0u8; len];
            stream.read_by(&mut url, deadline)?;
            Ok(Frame::Link(url))
        }
        _ => Err(ErrorKind::InvalidData.into()),
    }
}

/// Serves one connection, its reads and its answer bound together by `CLOSE_WAIT_MS`. The frame
/// is read outside the gate: a peer that stalls holds up only the connections behind it, never
/// the close.
fn answer(stream: UnixStream, own: u32, closer: &Closer, peer: PeerUid, out: &Out) {
    let deadline = Instant::now() + Duration::from_millis(CLOSE_WAIT_MS);
    match classify(peer(&stream).ok(), own) {
        Sender::Ours => {}
        Sender::Foreign(uid) => return refuse(Some(uid)),
        Sender::Unattributed => return refuse(None),
    }
    let Ok(mut stream) = Bounded::accepted(stream) else {
        return;
    };
    let Ok(frame) = read_frame(&mut stream, deadline) else {
        return;
    };
    let _gate = closer.gate.lock().unwrap_or_else(|e| e.into_inner());
    // `closing` is read under the gate: after a `close` that found the gate free, nothing reaches
    // `out`.
    let reply = if closer.closing.load(Ordering::Acquire) {
        ACK_CLOSING
    } else {
        match &frame {
            Frame::Focus => out(FOCUS_SIGNAL.as_bytes()),
            Frame::Link(url) => out(url),
        }
        ACK_TAKEN
    };
    // A client that left before its answer is not an error: the message was taken or turned away.
    let _ = stream.write_by(&[reply], deadline);
}

/// What one connection came to.
enum Exchange {
    Taken,
    Closing,
    /// Connected, but the message or the answer did not get through, or the answer byte is unknown.
    Unanswered,
    /// No candidate connected, and each one a holder could bind at had no socket or no listener.
    NoListener,
    /// No candidate connected, and one failed for another reason, such as a timeout, or none
    /// could hold a socket.
    Failed,
}

/// Sends `frame` to the first candidate that accepts a connection. A failed connect moves on to
/// the next candidate. A path too long for a socket is skipped, and any other failure outweighs
/// an absent holder: a candidate that timed out must not read as nothing listening.
fn exchange(paths: &[PathBuf], frame: &[u8], deadline: Instant) -> Exchange {
    let mut connected = None;
    let mut absent = false;
    let mut unreached = false;
    for path in paths {
        match connect_by(path, deadline) {
            Ok(stream) => {
                connected = Some(stream);
                break;
            }
            Err(e) => match e.kind() {
                ErrorKind::NotFound | ErrorKind::ConnectionRefused => absent = true,
                // `connect_by` refuses a path `sun_path` cannot hold: no holder can bind there.
                ErrorKind::InvalidInput => {}
                _ => unreached = true,
            },
        }
    }
    let Some(mut stream) = connected else {
        return if absent && !unreached {
            Exchange::NoListener
        } else {
            Exchange::Failed
        };
    };
    let mut ack = [0u8; 1];
    let answered = stream
        .write_by(frame, deadline)
        .and_then(|()| stream.read_by(&mut ack, deadline));
    match (answered, ack[0]) {
        (Ok(()), ACK_TAKEN) => Exchange::Taken,
        (Ok(()), ACK_CLOSING) => Exchange::Closing,
        _ => Exchange::Unanswered,
    }
}

/// The later of `deadline` and `CLOSE_WAIT_MS` from now. The holder bounds each connection to
/// `CLOSE_WAIT_MS`, and a launch that spent its budget on events still gets its answer.
fn waiting_until(deadline: Instant) -> Instant {
    deadline.max(Instant::now() + Duration::from_millis(CLOSE_WAIT_MS))
}

/// Asks for the window with a deadline of its own: the link that got no answer may have used up
/// the one it had.
fn ask_focus(paths: &[PathBuf], deadline: Instant) -> Focus {
    match exchange(paths, &[TAG_FOCUS], waiting_until(deadline)) {
        Exchange::Taken => Focus::Asked,
        _ => Focus::NotAsked,
    }
}

/// Hands over the link, or a focus request when there is none. A link that was too long or got no
/// answer is followed by a focus request. Each message is a connection of its own, waiting until
/// the later of `deadline` and `CLOSE_WAIT_MS` from now.
fn connect_and_send(paths: &[PathBuf], url: Option<&str>, deadline: Instant) -> Attempt {
    let deadline = waiting_until(deadline);
    let Some(url) = url else {
        return match exchange(paths, &[TAG_FOCUS], deadline) {
            Exchange::Taken => Attempt {
                link: HandOff::Landed,
                focus: Focus::Asked,
            },
            Exchange::Closing => Attempt::unasked(HandOff::Closing),
            Exchange::Unanswered => Attempt::unasked(HandOff::Unanswered),
            Exchange::NoListener => Attempt::unasked(HandOff::NoListener),
            Exchange::Failed => Attempt::unasked(HandOff::Failed),
        };
    };
    let len = match u16::try_from(url.len()) {
        Ok(len) if url.len() <= MAX_LINK => len.to_be_bytes(),
        _ => return too_long(paths, deadline),
    };
    let mut frame = vec![TAG_LINK, len[0], len[1]];
    frame.extend_from_slice(url.as_bytes());
    match exchange(paths, &frame, deadline) {
        Exchange::Taken => Attempt::unasked(HandOff::Landed),
        // No focus request either: it would be turned away the same way.
        Exchange::Closing => Attempt::unasked(HandOff::Closing),
        Exchange::NoListener => Attempt::unasked(HandOff::NoListener),
        Exchange::Failed => Attempt::unasked(HandOff::Failed),
        // No answer came for the link; the window should still be asked to come forward.
        Exchange::Unanswered => Attempt {
            link: HandOff::Unanswered,
            focus: ask_focus(paths, deadline),
        },
    }
}

fn too_long(paths: &[PathBuf], deadline: Instant) -> Attempt {
    Attempt {
        link: HandOff::TooLong,
        focus: ask_focus(paths, deadline),
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/platform/app_lock/stream_channel.rs"]
mod tests;
