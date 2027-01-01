use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use tokio::sync::{mpsc, oneshot};

mod bucket;
mod governor;
mod queue;

pub use governor::spawn_governor;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TrafficClass {
    Playback,
    Preload,
}

/// Shared atomic counters updated by StreamingBuffer read/write operations.
/// The governor reads these on every tick (25 ms) to compute hysteresis.
#[derive(Default)]
pub struct BufferProgress {
    pub written: AtomicU64,
    pub read_pos: AtomicU64,
    pub total_len: AtomicU64,
    pub bitrate_bps: AtomicU64,
    /// true when the player is actively playing (not paused/stopped).
    playback_active: AtomicBool,
    /// Set by Seek when a Range restart is triggered.
    /// Governor boosts playback rate until ahead is comfortable or timeout.
    seek_boost: AtomicBool,
    /// Set by handle_seek to pause preload during seeks.
    /// Governor reads this and applies a preload cooldown (no rate boost).
    seek_preload_pause: AtomicBool,
    /// The crossfade setting in seconds, mirrored here because it is what decides how
    /// much a preload must be allowed through a shut gate. Zero when the feature is off,
    /// and then the allowance is the probe head alone. Not per-track state. `reset`
    /// leaves it alone.
    crossfade_secs: AtomicU64,
    /// Bumped every time the counters above begin describing a DIFFERENT track.
    ///
    /// Inferred before from `total_len` returning to zero, which only a load passes through:
    /// a crossfade promotion rewrites the totals in place, from one track's length straight to
    /// the next, so an allowance the outgoing track had spent stayed spent for the incoming one.
    track_gen: AtomicU64,
}

impl BufferProgress {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_playback_active(&self) -> bool {
        self.playback_active.load(Relaxed)
    }

    pub fn set_playback_active(&self, active: bool) {
        self.playback_active.store(active, Relaxed);
    }

    pub fn set_crossfade_secs(&self, secs: u8) {
        self.crossfade_secs.store(secs as u64, Relaxed);
    }

    /// Announce that the counters now describe a different track. Every path that makes
    /// one current owes this call, whether it zeroes the counters first or overwrites
    /// them where they stand.
    pub fn begin_track(&self) {
        self.track_gen.fetch_add(1, Relaxed);
    }

    fn track_gen(&self) -> u64 {
        self.track_gen.load(Relaxed)
    }

    /// Bytes a preload may draw through a shut gate for the current track.
    ///
    /// Sized to the fade rather than to the probe head: the head only has to make the buffer
    /// readable, where the FADE has to be audible, and under the head-sized allowance a 74.9 MB
    /// track buffered 1.7 MB in the nine seconds it had, giving 4.21s of a six second fade. The
    /// playing track's bitrate stands in for the incoming one's, unknown until it is probed;
    /// when they differ the fade shortens rather than breaks.
    fn head_allowance(&self) -> u64 {
        let secs = self.crossfade_secs.load(Relaxed);
        let bitrate = self.bitrate_bps.load(Relaxed);
        if secs == 0 || bitrate == 0 {
            return PRELOAD_HEAD_ALLOWANCE;
        }
        PRELOAD_HEAD_ALLOWANCE.max(secs.saturating_mul(bitrate))
    }

    /// Request the boosted playback rate. The reader is waiting on bytes a Range restart has
    /// to fetch from a cold offset, and the starvation watchdog can only infer that later,
    /// from an `ahead` the restart just made meaningless.
    pub fn request_seek_boost(&self) {
        self.seek_boost.store(true, Relaxed);
    }

    fn take_seek_boost(&self) -> bool {
        self.seek_boost.swap(false, Relaxed)
    }

    /// Whether a boost is pending, left for the governor to take.
    #[cfg(test)]
    pub(crate) fn seek_boost_pending(&self) -> bool {
        self.seek_boost.load(Relaxed)
    }

    /// Request a preload pause during seek (no rate boost, just cooldown).
    pub fn request_seek_preload_pause(&self) {
        self.seek_preload_pause.store(true, Relaxed);
    }

    fn take_seek_preload_pause(&self) -> bool {
        self.seek_preload_pause.swap(false, Relaxed)
    }

    /// Bytes buffered ahead of the decoder read position.
    pub fn ahead(&self) -> u64 {
        self.written
            .load(Relaxed)
            .saturating_sub(self.read_pos.load(Relaxed))
    }

    /// Seconds of audio buffered ahead, or None if bitrate is unknown.
    pub fn ahead_seconds(&self) -> Option<f64> {
        let bps = self.bitrate_bps.load(Relaxed);
        if bps == 0 {
            return None;
        }
        Some(self.ahead() as f64 / bps as f64)
    }

    pub fn reset(&self) {
        self.written.store(0, Relaxed);
        self.read_pos.store(0, Relaxed);
        self.total_len.store(0, Relaxed);
        self.bitrate_bps.store(0, Relaxed);
        self.playback_active.store(false, Relaxed);
        self.seek_boost.store(false, Relaxed);
        self.seek_preload_pause.store(false, Relaxed);
        // A reset only ever precedes a new track, and the counters it zeroes are the
        // same ones the generation guards.
        self.begin_track();
    }
}

/// The floor of the allowance above, used when the crossfade is off or the bitrate is
/// not known yet. Twice `HEAD_TARGET_BYTES` in `audio::preload`; a staged head lands
/// with margin rather than exactly on the limit.
const PRELOAD_HEAD_ALLOWANCE: u64 = 128 * 1024;

struct TokenRequest {
    class: TrafficClass,
    bytes: u32,
    /// Tokens still owed for this request. Decremented in passes by serve_queue.
    remaining: u32,
    reply: oneshot::Sender<()>,
}

#[derive(Clone)]
pub struct GovernorHandle {
    request_tx: mpsc::Sender<TokenRequest>,
    buffer_progress: Arc<BufferProgress>,
}

impl GovernorHandle {
    /// Request `bytes` worth of bandwidth for `class`.
    /// Blocks (async) until tokens are granted.
    /// If the governor task is dead, returns immediately (ungoverned fallback).
    pub async fn acquire(&self, class: TrafficClass, bytes: u32) {
        let (tx, rx) = oneshot::channel();
        let req = TokenRequest {
            class,
            bytes,
            remaining: bytes,
            reply: tx,
        };
        if self.request_tx.send(req).await.is_err() {
            return; // governor dead - fallback
        }
        let _ = rx.await;
    }

    pub fn buffer_progress(&self) -> &Arc<BufferProgress> {
        &self.buffer_progress
    }

    pub fn reset_buffer_progress(&self) {
        self.buffer_progress.reset();
    }

    /// A handle with no task behind it: `acquire` returns at once, as it does once
    /// a governor has died, and no loop consumes the progress it carries.
    #[cfg(test)]
    pub(crate) fn ungoverned() -> Self {
        let (request_tx, _) = mpsc::channel::<TokenRequest>(1);
        GovernorHandle {
            request_tx,
            buffer_progress: Arc::new(BufferProgress::new()),
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/bandwidth/fixture.rs"]
mod fixture;
