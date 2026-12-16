//! The channel a second launch hands its link or focus request to: an AF_UNIX stream socket,
//! one message per connection and one byte back (`1` taken, `2` the holder is closing).
//! A datagram carries no answer, and the `2` is what sends a launch to wait for the lock.

use std::fs::File;
use std::io::{ErrorKind, Read, Write};
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use super::unix_common::{
    CHANNEL_DIR_FORBIDDEN, Cause, Exit, FALLBACK_DIR, FOCUS_SIGNAL, Fate, LOCK_POLL_MS, Sender,
    Taken, channel_name, check_dir, classify, own_uid, patience, refuse, report_hand_off,
    run_dir_in, take,
};
use super::{Attempt, CLOSE_WAIT_MS, Focus, HANDOFF_BUDGET_MS, HandOff, MAX_LINK, Unserved};

const TAG_FOCUS: u8 = b'F';
const TAG_LINK: u8 = b'L';
const ACK_TAKEN: u8 = 1;
const ACK_CLOSING: u8 = 2;

/// Owner read-write. Linux's `CHANNEL_MODE` adds the sticky bit that exempts a file of the XDG
/// runtime directory from its clean-up. The system's per-user temp directory may be cleaned of
/// files unused for 3 days by default (`man confstr`); no document says a sticky bit spares one.
const SOCKET_MODE: u32 = 0o600;

/// How often `lock_within` looks at the gate, as `join_within` looks at a listener.
const GATE_POLL: Duration = Duration::from_millis(1);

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

/// What a launch read from the system's launch events while it found the lock taken.
pub(super) enum Drained {
    /// The link the launch was started for.
    Link(String),
    /// Launch events arrived and none carried a readable link.
    NoLink,
    /// No launch event arrived in the time given.
    #[cfg(target_os = "macos")]
    TimedOut,
}

/// What reading the launch events found, and how many links they carried that could not be taken:
/// a lower bound, counting a link after the first and one with no readable string.
pub(super) struct Late {
    pub(super) read: Drained,
    pub(super) unread: usize,
}

/// How a launch ended.
pub(super) enum Acquired {
    /// Another instance took what this launch carried, or the launch logged why that may not have
    /// happened. The process exits.
    Left,
    /// This process goes on: as the lock holder (`guard` set), or as a launch whose guard stood
    /// down (`unserved` names why).
    Running {
        guard: Option<Guard>,
        unserved: Vec<Unserved>,
        /// A link read from the launch events that no other instance confirmed taking, older than
        /// any link clicked later.
        late_link: Option<String>,
    },
}

/// Held for the process lifetime. The thread that accepts owns the listener.
pub(crate) struct Guard {
    _lock: File,
    pub(super) closer: Arc<Closer>,
    fate: Option<Arc<Fate>>,
}

impl Guard {
    /// Says the death that came before the session log was ours, and the reader says its own
    /// from here on.
    pub(super) fn report_deaths(&self) {
        if let Some(fate) = &self.fate {
            fate.report();
        }
    }
}

/// What turns the channel away: a flag the service reads before it takes a message, and a gate it
/// holds around that read, the delivery and the answer.
pub(super) struct Closer {
    closing: AtomicBool,
    gate: Mutex<()>,
}

impl Closer {
    /// Turns away every message from now on. Idempotent, and takes no lock.
    pub(super) fn stop(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// [`stop`](Closer::stop), then waits up to `CLOSE_WAIT_MS` for a message in the middle of
    /// being taken. Unless that wait runs out, nothing more reaches the running instance after it.
    pub(super) fn close(&self) {
        self.stop();
        if !lock_within(&self.gate, Duration::from_millis(CLOSE_WAIT_MS)) {
            crate::verr!("[LOCK]   a channel listener did not stop; a link may be left unread");
        }
    }
}

/// Waits for `gate` to be free, but no longer than `budget`.
fn lock_within(gate: &Mutex<()>, budget: Duration) -> bool {
    let deadline = Instant::now() + budget;
    loop {
        match gate.try_lock() {
            Ok(_) | Err(TryLockError::Poisoned(_)) => return true,
            Err(TryLockError::WouldBlock) => {}
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(GATE_POLL);
    }
}

/// Where a holder of `data_dir` can be reached, in the order tried: its own private directory,
/// then `extra_dir`, the fallback when the first cannot be used or bound.
pub(super) fn candidates(data_dir: &Path, extra_dir: Option<&Path>) -> Vec<PathBuf> {
    let name = channel_name(data_dir);
    let mut paths = vec![data_dir.join(FALLBACK_DIR).join(&name)];
    paths.extend(extra_dir.map(|dir| dir.join(&name)));
    paths
}

/// `acquire_or_signal` on the given directories: takes the lock, or hands this launch's link to
/// its holder, waiting out one that is leaving. A launch with no link on its command line calls
/// `late` once, when it first finds the lock taken, passing what is left of the deadline.
pub(super) fn acquire_in(
    data_dir: &Path,
    extra_dir: Option<PathBuf>,
    wiring: &Wiring,
    url: Option<&str>,
    late: impl FnOnce(Duration) -> Late,
) -> Acquired {
    let own = own_uid();
    let deadline = Instant::now() + Duration::from_millis(HANDOFF_BUDGET_MS);
    let paths = candidates(data_dir, extra_dir.as_deref());
    let mut unbound_since: Option<Instant> = None;
    let mut waited = false;
    let mut late = url.is_none().then_some(late);
    let mut timed_out = false;
    let mut unread = 0;
    let mut late_link: Option<String> = None;
    loop {
        match take(data_dir, own) {
            Ok(Taken::Held(lock)) => {
                if waited {
                    crate::vprintln!("[LOCK]   The previous instance has left; taking over");
                }
                let (guard, mut unserved) = hold(data_dir, extra_dir.as_deref(), own, lock, wiring);
                if timed_out {
                    unserved.push(Unserved::NoLaunchEvent);
                }
                if unread > 0 {
                    unserved.push(Unserved::LinksUnread(unread));
                }
                return Acquired::Running {
                    guard: Some(guard),
                    unserved,
                    late_link,
                };
            }
            Ok(Taken::Busy) => {
                if let Some(late) = late.take() {
                    let read = late(deadline.saturating_duration_since(Instant::now()));
                    unread = read.unread;
                    (late_link, timed_out) = match read.read {
                        Drained::Link(link) => (Some(link), false),
                        Drained::NoLink => (None, false),
                        #[cfg(target_os = "macos")]
                        Drained::TimedOut => (None, true),
                    };
                }
                let carried = url.or(late_link.as_deref());
                let outcome = connect_and_send(&paths, carried, deadline);
                let until = patience(&outcome.link, true, &mut unbound_since, deadline);
                if until.is_some_and(|until| Instant::now() < until) {
                    waited = true;
                    std::thread::sleep(Duration::from_millis(LOCK_POLL_MS));
                    continue;
                }
                report_hand_off(carried, &outcome);
                if timed_out {
                    crate::verr!(
                        "[LOCK]   no launch event arrived within the wait; a link clicked for this launch may be lost"
                    );
                }
                if unread > 0 {
                    crate::verr!(
                        "[LOCK]   at least {unread} more launch link(s) could not be read; they may be lost"
                    );
                }
                return Acquired::Left;
            }
            Err(cause) => {
                let mut unserved = vec![Unserved::Unguarded(cause)];
                // The socket may answer where the lock file does not: the link read from the
                // launch events is offered to its holder, and stays with this launch unless the
                // holder confirms taking it.
                if let Some(link) = late_link.take() {
                    let outcome = connect_and_send(&paths, Some(&link), deadline);
                    if outcome.link != HandOff::Landed {
                        unserved.push(Unserved::LateLink(outcome.link.reason()));
                        late_link = Some(link);
                    }
                }
                if timed_out {
                    unserved.push(Unserved::NoLaunchEvent);
                }
                if unread > 0 {
                    unserved.push(Unserved::LinksUnread(unread));
                }
                return Acquired::Running {
                    guard: None,
                    unserved,
                    late_link,
                };
            }
        }
    }
}

/// The first instance: binds its channel under the lock and starts the thread that serves it.
fn hold(
    data_dir: &Path,
    extra_dir: Option<&Path>,
    own: u32,
    lock: File,
    wiring: &Wiring,
) -> (Guard, Vec<Unserved>) {
    let closer = Arc::new(Closer {
        closing: AtomicBool::new(false),
        gate: Mutex::new(()),
    });
    let mut unserved = Vec::new();
    let mut fate = None;
    match bind_first(data_dir, extra_dir, own) {
        Ok(listener) => {
            let served = Arc::new(Fate::new("channel"));
            let (thread_closer, thread_fate) = (Arc::clone(&closer), Arc::clone(&served));
            let (peer, out) = (wiring.peer, Arc::clone(&wiring.out));
            // The listener moves into the thread: a failed spawn drops it, and a launch then
            // finds nothing listening instead of a socket nobody reads.
            let spawned = std::thread::Builder::new()
                .name("app-focus-listener".to_owned())
                .spawn(move || serve(&listener, &thread_closer, peer, &out, &thread_fate));
            match spawned {
                Ok(_) => fate = Some(served),
                Err(e) => unserved.push(Unserved::Channel(e)),
            }
        }
        Err(unbound) => unserved.push(unbound),
    }
    (
        Guard {
            _lock: lock,
            closer,
            fate,
        },
        unserved,
    )
}

/// Binds the first candidate with a usable directory where the bind succeeds. Only the lock holder
/// binds: a socket file already there belongs to a holder that is gone, and unlinking it cannot
/// cut off a live one.
fn bind_first(
    data_dir: &Path,
    extra_dir: Option<&Path>,
    own: u32,
) -> Result<UnixListener, Unserved> {
    let mut last = None;
    for (index, path) in candidates(data_dir, extra_dir).iter().enumerate() {
        let usable = match index {
            0 => run_dir_in(data_dir, own).is_some(),
            _ => path.parent().is_some_and(|dir| {
                dir.is_absolute() && check_dir(dir, own, CHANNEL_DIR_FORBIDDEN).is_ok()
            }),
        };
        if !usable {
            continue;
        }
        match bind_at(path) {
            Ok(listener) => return Ok(listener),
            Err(e) => last = Some(e),
        }
    }
    Err(last.map_or(Unserved::NoChannelDir, Unserved::Bind))
}

fn bind_at(path: &Path) -> std::io::Result<UnixListener> {
    match std::fs::remove_file(path) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::NotFound => {}
        Err(e) => return Err(e),
    }
    let listener = UnixListener::bind(path)?;
    // Still under the lock: a refused mode leaves no socket behind.
    if let Err(e) = std::fs::set_permissions(path, std::fs::Permissions::from_mode(SOCKET_MODE)) {
        let _ = std::fs::remove_file(path);
        return Err(e);
    }
    Ok(listener)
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

/// The accepting thread, which a close does not end: a listener closed at the quit would show a
/// client `ECONNREFUSED`, which it cannot tell from a holder that has not bound yet.
fn serve(listener: &UnixListener, closer: &Closer, peer: PeerUid, out: &Out, fate: &Fate) {
    let own = own_uid();
    let mut exit = Exit {
        fate,
        cause: Some(Cause::Panicked),
    };
    let mut starved = false;
    loop {
        let stream = match listener.accept() {
            Ok((stream, _)) => {
                starved = false;
                stream
            }
            Err(e)
                if matches!(
                    e.kind(),
                    ErrorKind::Interrupted | ErrorKind::ConnectionAborted
                ) =>
            {
                continue;
            }
            // The connection stays queued until a descriptor or memory is freed elsewhere. A pause
            // of one `LOCK_POLL_MS` keeps the channel alive, where returning would end it.
            // `starved` passes only the first of a run of such failures to `fate`.
            Err(e) if out_of_resources(&e) => {
                if !starved {
                    starved = true;
                    fate.died(Cause::Starved(e));
                }
                std::thread::sleep(Duration::from_millis(LOCK_POLL_MS));
                continue;
            }
            Err(e) => {
                exit.cause = Some(Cause::Failed(e));
                return;
            }
        };
        answer(stream, own, closer, peer, out);
    }
}

/// The process or the system is out of descriptors or memory for one more connection.
fn out_of_resources(error: &std::io::Error) -> bool {
    matches!(
        error.raw_os_error(),
        Some(libc::EMFILE | libc::ENFILE | libc::ENOBUFS | libc::ENOMEM)
    )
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
