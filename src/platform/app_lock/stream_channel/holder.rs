//! The holder's end: binding the channel under the lock, and answering each connection.

use std::fs::File;
use std::io::ErrorKind;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::net::{UnixListener, UnixStream};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, TryLockError};
use std::time::{Duration, Instant};

use super::bounded::Bounded;
use super::{ACK_CLOSING, ACK_TAKEN, Out, PeerUid, TAG_FOCUS, TAG_LINK, Wiring, candidates};
use crate::platform::app_lock::unix_common::{
    CHANNEL_DIR_FORBIDDEN, Cause, Exit, FOCUS_SIGNAL, Fate, LOCK_POLL_MS, Sender, check_dir,
    classify, own_uid, refuse, run_dir_in,
};
use crate::platform::app_lock::{CLOSE_WAIT_MS, MAX_LINK, Unserved};

/// Owner read-write. Linux's `CHANNEL_MODE` adds the sticky bit that exempts a file of the XDG
/// runtime directory from its clean-up. The system's per-user temp directory may be cleaned of
/// files unused for 3 days by default (`man confstr`); no document says a sticky bit spares one.
const SOCKET_MODE: u32 = 0o600;

/// How often `lock_within` looks at the gate, as `join_within` looks at a listener.
const GATE_POLL: Duration = Duration::from_millis(1);

/// Held for the process lifetime. The thread that accepts owns the listener.
pub(crate) struct Guard {
    _lock: File,
    pub(in crate::platform::app_lock) closer: Arc<Closer>,
    fate: Option<Arc<Fate>>,
}

impl Guard {
    /// Says the death that came before the session log was ours, and the reader says its own
    /// from here on.
    pub(in crate::platform::app_lock) fn report_deaths(&self) {
        if let Some(fate) = &self.fate {
            fate.report();
        }
    }
}

/// What turns the channel away: a flag the service reads before it takes a message, and a gate it
/// holds around that read, the delivery and the answer.
pub(in crate::platform::app_lock) struct Closer {
    closing: AtomicBool,
    gate: Mutex<()>,
}

impl Closer {
    /// Turns away every message from now on. Idempotent, and takes no lock.
    pub(in crate::platform::app_lock) fn stop(&self) {
        self.closing.store(true, Ordering::Release);
    }

    /// [`stop`](Closer::stop), then waits up to `CLOSE_WAIT_MS` for a message in the middle of
    /// being taken. Unless that wait runs out, nothing more reaches the running instance after it.
    pub(in crate::platform::app_lock) fn close(&self) {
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

/// The first instance: binds its channel under the lock and starts the thread that serves it.
pub(super) fn hold(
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

#[cfg(test)]
#[path = "../../../../tests/unit/platform/app_lock/stream_channel/holder.rs"]
mod tests;
