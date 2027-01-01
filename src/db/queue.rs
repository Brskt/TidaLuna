//! The actor's queue: its capacity, the permits of blocking calls, and the overflow of a full one.

use super::{BoxedFn, admission};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Condvar, Mutex};

/// Operations the actor's channel holds before a sender waits. It has room for every admitted
/// operation, one write per setting, every permitted blocking call and the quit path's senders.
/// The user's decided writes, bounded by their caller, take the room left over, then the overflow.
pub(crate) const QUEUE_CAPACITY: usize = 1024;

/// Blocking calls that may hold a place in the queue at once; one more waits for a permit, out of
/// it. The callers it holds: the pass lock's holder (1), the UI thread (1), the boot (1), the
/// launch check's lane (4), the manual update check (1) and an update's apply (1).
const CALLS_AT_ONCE: usize = 9;

/// Threads that may block on a full queue at quit without a permit: on an orderly quit, the
/// `quit-flush` thread and the main thread. A forced one (repeated signal, watchdog, a refusal to
/// start) adds a few more, which the margin absorbs; a sender over it only waits.
const QUIT_SENDERS: usize = 2;

const _: () =
    assert!(admission::TOTAL_OPS + Setting::COUNT + CALLS_AT_ONCE + QUIT_SENDERS <= QUEUE_CAPACITY);

/// A setting whose newest value is all that counts: [`super::DbActor::post_latest`] keeps at most one
/// write per setting waiting.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Setting {
    CloseToTray,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    VolumeSync,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    Asio,
    UpdateAutoCheck,
    PluginUpdateAtBoot,
    UpdateChannel,
    LogLevel,
    Console,
    Crossfade,
    VideoCodec,
    AudioCacheEnabled,
    AudioCacheGb,
    ReceiverAlwaysOn,
    UpdateSkipVersion,
    StoreRepairAck,
    WindowState,
    #[cfg(any(target_os = "windows", test))]
    SyncedOutputs,
    /// Stays last: it sizes [`Setting::COUNT`].
    OutputLevel,
}

impl Setting {
    pub(super) const COUNT: usize = Self::OutputLevel as usize + 1;
}

/// Runs that did not fit in a full queue; the actor runs them before its next message. A write
/// that must land neither waits nor is refused, and may overtake messages queued earlier, as a
/// setting's newest value can.
#[derive(Default)]
pub(super) struct Overflow {
    runs: Mutex<Vec<BoxedFn>>,
    /// Set when runs are pushed; the actor clears it on every message and locks only if it was set.
    waiting: AtomicBool,
}

impl Overflow {
    pub(super) fn push(&self, run: BoxedFn) {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(run);
        self.waiting.store(true, Ordering::Release);
    }

    pub(super) fn drain(&self) -> Vec<BoxedFn> {
        if !self.waiting.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        std::mem::take(&mut *self.runs.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The permits of [`CALLS_AT_ONCE`]: a blocking call takes one before it queues and gives it back
/// once answered; a call past the budget waits here, not in the queue.
pub(super) struct Gate {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            free: Mutex::new(CALLS_AT_ONCE),
            freed: Condvar::new(),
        }
    }
}

impl Gate {
    /// The permit is created under the lock that decremented the count, leaving no window for an
    /// unwind in between; dropping it restores the count, on unwind too.
    pub(super) fn acquire(&self) -> Permit<'_> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = self.freed.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        Permit(self)
    }
}

pub(super) struct Permit<'a>(&'a Gate);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}
