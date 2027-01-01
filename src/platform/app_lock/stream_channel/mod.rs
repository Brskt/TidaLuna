//! The channel a second launch hands its link or focus request to: an AF_UNIX stream socket,
//! one message per connection and one byte back (`1` taken, `2` the holder is closing).
//! A datagram carries no answer, and the `2` is what sends a launch to wait for the lock.

mod bounded;
mod hand_off;
mod holder;

#[cfg(target_os = "macos")]
pub(super) use holder::Closer;
pub(super) use holder::Guard;

use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::unix_common::{
    FALLBACK_DIR, LOCK_POLL_MS, Taken, channel_name, own_uid, patience, report_hand_off, take,
};
use super::{HANDOFF_BUDGET_MS, HandOff, Unserved};
use hand_off::connect_and_send;
use holder::hold;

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

#[cfg(test)]
#[path = "../../../../tests/unit/platform/app_lock/stream_channel.rs"]
mod tests;
