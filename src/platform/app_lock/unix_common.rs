//! What the Unix guards share: the lock file, the directory checks, the account
//! attribution of a peer, the reader's death record, and the loser's waiting rules.

use std::fs::{File, OpenOptions, TryLockError};
use std::hash::Hasher;
use std::io::ErrorKind;
use std::os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use super::{Attempt, HandOff, NO_LISTENER_GRACE_MS, Unguarded, post_focus};

/// Who sent a message, as the kernel reports it rather than as the payload claims.
///
/// The channel's socket sits in a directory no other account can enter. Linux also keeps the
/// legacy abstract name bound, and `unix(7)` says an abstract socket has no permission model:
/// every process in the same network namespace can reach it, whoever owns it.
#[derive(Debug, PartialEq)]
pub(super) enum Sender {
    /// Credentials the kernel vouched for, naming this process's own user.
    Ours,
    /// Another local user. Nothing here is theirs to drive.
    Foreign(u32),
    /// No credential arrived, leaving nobody to attribute it to.
    Unattributed,
}

/// The verdict on a peer's uid, kept off the receive path.
pub(super) fn classify(peer: Option<u32>, own: u32) -> Sender {
    match peer {
        Some(uid) if uid == own => Sender::Ours,
        Some(uid) => Sender::Foreign(uid),
        None => Sender::Unattributed,
    }
}

pub(super) fn own_uid() -> u32 {
    // SAFETY: reads the calling process's real uid and cannot fail.
    unsafe { libc::getuid() }
}

/// The message `dispatch` reads as a focus request. Linux sends it on the wire when a launch has
/// no URL; the stream channel turns its `F` frame into it. One socket carries both meanings here,
/// unlike Windows, where the deep link has a channel of its own.
pub(super) const FOCUS_SIGNAL: &str = "focus";

/// The lock is a file in the data directory it guards: every launch that would
/// share the database takes the same lock, whatever its environment.
const LOCK_FILE: &str = "instance.lock";

/// Group and other bits a channel directory must not carry: its socket is
/// reachable by whoever can enter it.
pub(super) const CHANNEL_DIR_FORBIDDEN: u32 = 0o077;

/// The channel's own directory inside the data directory: Linux falls back to it when the
/// runtime directory is not private, and macOS tries it first.
pub(super) const FALLBACK_DIR: &str = "run";

/// How often a try is repeated: a launch waiting for the lock, the channel's service retrying an
/// `accept` that ran out of resources, a connect finding a full queue. `std` has no lock wait
/// with a deadline.
pub(super) const LOCK_POLL_MS: u64 = 10;

pub(super) fn data_dir_hash(data_dir: &Path) -> u64 {
    let mut hasher = fnv::FnvHasher::default();
    hasher.write(data_dir.to_string_lossy().as_bytes());
    hasher.finish()
}

/// Keyed on the data directory, like the lock: two data directories of one
/// account never share a channel.
pub(super) fn channel_name(data_dir: &Path) -> String {
    format!("tidalunar-{:016x}.sock", data_dir_hash(data_dir))
}

/// Why a directory cannot carry the lock or the channel.
#[derive(Debug, PartialEq)]
pub(super) enum DirRefusal {
    Missing,
    /// A file, or a symlink: what gets checked must be what gets used.
    NotADirectory,
    /// Owned by another uid, kept for the log line.
    NotOurs(u32),
    /// The mode, carrying a bit `forbidden` names.
    OpenToOthers(u32),
}

/// A real directory, owned by `own`, with none of the `forbidden` bits.
///
/// Checked on the path, not a descriptor: replacing the directory between
/// this check and the bind needs write access to its parent, which is ours
/// for `FALLBACK_DIR` and root's for `/run/user`.
pub(super) fn check_dir(path: &Path, own: u32, forbidden: u32) -> Result<(), DirRefusal> {
    check_meta(std::fs::symlink_metadata(path), own, forbidden)
}

/// The data directory, owned by `own`, its mode unchecked: the database lives
/// there too, and a lock is no more private than it. It may be a symlink, as
/// when its owner moved it to another disk; what must be ours is where it
/// leads, and the link sits in a parent only its owner can change.
fn check_data_dir(path: &Path, own: u32) -> Result<(), DirRefusal> {
    check_meta(std::fs::metadata(path), own, 0)
}

fn check_meta(
    meta: std::io::Result<std::fs::Metadata>,
    own: u32,
    forbidden: u32,
) -> Result<(), DirRefusal> {
    let meta = meta.map_err(|_| DirRefusal::Missing)?;
    if !meta.file_type().is_dir() {
        return Err(DirRefusal::NotADirectory);
    }
    if meta.uid() != own {
        return Err(DirRefusal::NotOurs(meta.uid()));
    }
    let mode = meta.mode() & 0o7777;
    if mode & forbidden != 0 {
        return Err(DirRefusal::OpenToOthers(mode));
    }
    Ok(())
}

/// Our own private directory for the channel inside the data directory. `None`
/// when it cannot be made or is not private.
pub(super) fn run_dir_in(data_dir: &Path, own: u32) -> Option<PathBuf> {
    let run = data_dir.join(FALLBACK_DIR);
    match std::fs::DirBuilder::new().mode(0o700).create(&run) {
        Ok(()) => {}
        Err(e) if e.kind() == ErrorKind::AlreadyExists => {}
        Err(_) => return None,
    }
    check_dir(&run, own, CHANNEL_DIR_FORBIDDEN)
        .is_ok()
        .then_some(run)
}

/// What the lock file made of this launch.
pub(super) enum Taken {
    /// This process holds the lock for as long as it keeps this `File` open.
    Held(File),
    /// Another process of this account holds it. The file is closed before this returns.
    Busy,
}

/// Takes the data directory's lock, creating the directory and refusing one that is not ours.
/// Another process holding the lock is `Busy`, not an error.
pub(super) fn take(data_dir: &Path, own: u32) -> Result<Taken, Unguarded> {
    std::fs::create_dir_all(data_dir).map_err(Unguarded::DataDir)?;
    check_data_dir(data_dir, own).map_err(Unguarded::DataDirRefused)?;
    let lock = OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .mode(0o600)
        .open(data_dir.join(LOCK_FILE))
        .map_err(Unguarded::LockFile)?;
    match lock.try_lock() {
        Ok(()) => Ok(Taken::Held(lock)),
        Err(TryLockError::WouldBlock) => Ok(Taken::Busy),
        Err(TryLockError::Error(e)) => Err(Unguarded::Lock(e)),
    }
}

/// Why a reader left without being closed.
pub(super) enum Cause {
    Failed(std::io::Error),
    Panicked,
    /// Still running, but `accept` finds no descriptor or memory to take a connection with.
    #[cfg(all(unix, any(target_os = "macos", test)))]
    Starved(std::io::Error),
}

enum Standing {
    /// The session log is not ours yet, and the reader still runs or has died unheard.
    Waiting(Option<Cause>),
    /// `report_channels` has run: a later death is said where it happens.
    Reported,
}

/// What became of one socket's reader. The mutex makes recording and saying
/// atomic: a death is said once, by `report_channels` if it came first and by
/// the reader if it came after.
pub(super) struct Fate {
    socket: &'static str,
    standing: Mutex<Standing>,
}

impl Fate {
    pub(super) fn new(socket: &'static str) -> Self {
        Self {
            socket,
            standing: Mutex::new(Standing::Waiting(None)),
        }
    }

    /// Records `cause` for `report`, or says it at once when `report` has run.
    pub(super) fn died(&self, cause: Cause) {
        let mut standing = self.standing.lock().unwrap_or_else(|e| e.into_inner());
        match &mut *standing {
            Standing::Waiting(slot) => *slot = Some(cause),
            Standing::Reported => {
                drop(standing);
                self.say(&cause);
            }
        }
    }

    pub(super) fn report(&self) {
        let before = std::mem::replace(
            &mut *self.standing.lock().unwrap_or_else(|e| e.into_inner()),
            Standing::Reported,
        );
        if let Standing::Waiting(Some(cause)) = before {
            self.say(&cause);
        }
    }

    /// Ungated: a reader that stopped leaves a socket nobody serves.
    fn say(&self, cause: &Cause) {
        match cause {
            Cause::Failed(e) => crate::verr!(
                "[LOCK]   the {} reader stopped ({e}); what reaches it is lost",
                self.socket
            ),
            Cause::Panicked => crate::verr!(
                "[LOCK]   the {} reader panicked; what reaches it is lost",
                self.socket
            ),
            #[cfg(all(unix, any(target_os = "macos", test)))]
            Cause::Starved(e) => crate::verr!(
                "[LOCK]   the {} reader cannot accept ({e}); what reaches it waits for resources",
                self.socket
            ),
        }
    }
}

/// Armed for the whole read loop. A loop that a close ends disarms it; any other way out (a
/// failed receive or accept, an unwind) is recorded.
pub(super) struct Exit<'a> {
    pub(super) fate: &'a Fate,
    pub(super) cause: Option<Cause>,
}

impl Drop for Exit<'_> {
    fn drop(&mut self) {
        if let Some(cause) = self.cause.take() {
            self.fate.died(cause);
        }
    }
}

/// Said once per run. A local process can repeat a refused message as fast
/// as it likes, and a log it can fill is a second defect.
pub(super) fn refuse(uid: Option<u32>) {
    static ANNOUNCED: AtomicBool = AtomicBool::new(false);
    if ANNOUNCED.swap(true, Ordering::Relaxed) {
        return;
    }
    match uid {
        Some(uid) => crate::vprintln!("[LOCK]   refused a signal from uid {uid}"),
        None => crate::vprintln!("[LOCK]   refused a signal nobody is named for"),
    }
}

/// Acts on a received message: the focus word, or bytes that are not UTF-8, raise the window;
/// anything else is delivered as a link.
pub(super) fn dispatch(payload: &[u8]) {
    match std::str::from_utf8(payload) {
        Ok(FOCUS_SIGNAL) => post_focus(),
        Ok(url) => crate::ui::deep_link::deliver(url),
        Err(_) => post_focus(),
    }
}

/// Until when a launch keeps trying after a hand-over that did not land, `None` to stop. A leaving
/// holder is waited for until `deadline`. With `has_addr`, a socket nothing listens on looks like
/// a holder that has not bound yet, and gets only the grace that race needs.
pub(super) fn patience(
    outcome: &HandOff,
    has_addr: bool,
    unbound_since: &mut Option<Instant>,
    deadline: Instant,
) -> Option<Instant> {
    match (outcome, has_addr) {
        (HandOff::Closing, _) => Some(deadline),
        (HandOff::NoListener, true) => {
            let since = *unbound_since.get_or_insert_with(Instant::now);
            let grace = Duration::from_millis(NO_LISTENER_GRACE_MS);
            Some((since + grace).min(deadline))
        }
        _ => None,
    }
}

pub(super) fn report_hand_off(url: Option<&str>, outcome: &Attempt) {
    match (url, &outcome.link) {
        (Some(_), HandOff::Landed) => {
            crate::vprintln!("[LOCK]   Handed a deep link to the running instance");
        }
        // Ungated like the rest: the wait ended with the old instance still
        // there, and the link it was waiting to carry goes nowhere.
        (Some(_), HandOff::Closing) => crate::verr!(
            "[LOCK]   deep link lost: the running instance was still closing after the wait"
        ),
        (None, HandOff::Closing) => crate::verr!(
            "[LOCK]   not started: the running instance was still closing after the wait"
        ),
        (Some(_), _) => outcome.report_lost(),
        (None, HandOff::Landed) => {
            crate::vprintln!("[LOCK]   Another instance is running; {}", outcome.focus);
        }
        (None, lost) => crate::verr!(
            "[LOCK]   could not reach the running instance ({})",
            lost.reason()
        ),
    }
}
