//! The governor: how fast playback may download, and when a preload may draw at all.

use super::bucket::TokenBucket;
use super::queue::{drain_queue_ungoverned, serve_queue};
use super::{BufferProgress, GovernorHandle, TokenRequest, TrafficClass};
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::Ordering::Relaxed;
use std::time::Instant;
use tokio::sync::mpsc;
use tokio::time::{self, MissedTickBehavior};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PreloadGate {
    Active,
    Paused,
}

impl PreloadGate {
    /// Update gate based on buffer state. Returns new gate value.
    fn update(self, bp: &BufferProgress) -> Self {
        let total_len = bp.total_len.load(Relaxed);
        // No active streaming playback -> preload always allowed
        if total_len == 0 {
            return PreloadGate::Active;
        }

        // Playback paused/stopped -> pause preload to save bandwidth
        if !bp.playback_active.load(Relaxed) {
            return PreloadGate::Paused;
        }

        let ahead = bp.ahead();
        match bp.ahead_seconds() {
            Some(secs) => match self {
                PreloadGate::Active if secs < 1.0 => PreloadGate::Paused,
                PreloadGate::Paused if secs > 2.0 => PreloadGate::Active,
                other => other,
            },
            // Bitrate unknown - fall back to byte thresholds sized for a typical FLAC rate
            None => match self {
                PreloadGate::Active if ahead < 200_000 => PreloadGate::Paused,
                PreloadGate::Paused if ahead > 400_000 => PreloadGate::Active,
                other => other,
            },
        }
    }
}

/// What a tick owes the preload queue.
///
/// Three independent facts decide it (a boost, the gate, a seek's cooldown), read in one place
/// because a chained `if` cannot express that: the second arm only re-tests what tells it apart
/// from the first, reads as though it tested them all, and the input it drops is invisible.
enum PreloadServe {
    /// A boost holds the link: playback is either starving or recovering a seek, and it gets
    /// the whole of it.
    Nothing,
    /// Playback is comfortably ahead and no seek is settling. Drain the queue at the preload
    /// bucket's own pace.
    Everything,
    /// The gate is shut, or a seek's cooldown is still running. Neither withholds the fade's
    /// own bytes: `head_allowance` sizes them, and the cooldown has nothing left to protect by
    /// the time it could withhold them: every serve arm already stands down for the boost,
    /// which is what covers the window a seek makes the listener wait through.
    FadeHead,
}

const TICK_MS: u64 = 25;
const PRELOAD_RATE: f64 = 500_000.0; // 500 KB/s
const PRELOAD_BURST: f64 = 32_000.0; // 32 KB
const METRICS_INTERVAL_TICKS: u32 = (5000 / TICK_MS) as u32; // five seconds, in ticks

// Adaptive playback rate: multipliers relative to track bitrate (bytes/sec).
// Fallback values used when bitrate is unknown (0).
const PLAYBACK_MULT: f64 = 5.0; // download at 5× real-time
const PLAYBACK_BURST_MULT: f64 = 0.3; // burst covers 0.3 s of audio
const FALLBACK_RATE: f64 = 1_500_000.0; // 5x an assumed 300 KB/s track
const FALLBACK_BURST: f64 = 48_000.0; // 48 KB

// Buffer-aware playback throttle: avoid downloading the entire file upfront.
// When the buffer is far enough ahead, pause token grants; resume when low.
const PLAYBACK_HIGH_WATER_SECS: f64 = 40.0; // pause download when 40s ahead
const PLAYBACK_LOW_WATER_SECS: f64 = 36.0; // resume when drops to 36s

// Seek boost: multipliers relative to track bitrate
const BOOST_MULT: f64 = 30.0; // 30× real-time after seek
const BOOST_BURST_MULT: f64 = 3.0; // prefill 3s of audio
const BOOST_AHEAD_SECS: f64 = 3.0; // exit boost when 3s ahead
const BOOST_TIMEOUT_MS: u64 = 2000; // exit after 2s max (safeguard)
const MIN_BOOST_AHEAD: u64 = 512 * 1024; // floor: must cover seek padding (512 KB)
const FALLBACK_BOOST_RATE: f64 = 10_000_000.0; // 10 MB/s
const FALLBACK_BOOST_BURST: f64 = 524_288.0; // 512 KB
const FALLBACK_BOOST_AHEAD: u64 = 512 * 1024; // 512 KB

// Starvation watchdog: auto-boost when buffer runs critically low during playback
const STARVATION_AHEAD_SECS: f64 = 1.0; // trigger when less than 1s buffered
const STARVATION_DELAY_MS: u64 = 300; // must persist 300ms before boosting
const STARVATION_AHEAD_FALLBACK: u64 = 128 * 1024; // 128 KB when bitrate unknown

/// Needs an entered runtime, which the loop runs on until its last handle drops.
pub fn spawn_governor() -> GovernorHandle {
    let (request_tx, request_rx) = mpsc::channel::<TokenRequest>(64);
    let buffer_progress = Arc::new(BufferProgress::new());

    let bp = buffer_progress.clone();
    tokio::spawn(governor_loop(request_rx, bp));

    GovernorHandle {
        request_tx,
        buffer_progress,
    }
}

struct GovernorState {
    playback_bucket: TokenBucket,
    preload_bucket: TokenBucket,
    playback_queue: VecDeque<TokenRequest>,
    preload_queue: VecDeque<TokenRequest>,
    gate: PreloadGate,
    boost_start: Option<Instant>,
    preload_cooldown_until: Option<Instant>,
    saved_rate: f64,
    saved_burst: f64,
    last_bitrate: u64,
    play_bytes: u64,
    preload_bytes: u64,
    pause_time: std::time::Duration,
    pause_start: Option<Instant>,
    tick_count: u32,
    starvation_since: Option<Instant>,
    playback_throttled: bool,
    /// The track generation the per-track state below belongs to.
    track_gen: u64,
    /// Bytes granted to the preload queue THROUGH a shut gate, for the current track.
    ///
    /// The gate pauses preloading whenever playback is under a second ahead: a track's start, a
    /// far seek, a link no faster than the track. The allowance is `head_allowance`, the fade's
    /// own seconds of audio once per track; everything past it still waits for the gate.
    preload_head_granted: u64,
}

impl GovernorState {
    fn new() -> Self {
        let (rate, burst) = playback_params(0);
        Self {
            playback_bucket: TokenBucket::new(rate, burst),
            preload_bucket: TokenBucket::new(PRELOAD_RATE, PRELOAD_BURST),
            playback_queue: VecDeque::new(),
            preload_queue: VecDeque::new(),
            gate: PreloadGate::Active,
            boost_start: None,
            preload_cooldown_until: None,
            track_gen: 0,
            preload_head_granted: 0,
            saved_rate: rate,
            saved_burst: burst,
            last_bitrate: 0,
            play_bytes: 0,
            preload_bytes: 0,
            pause_time: std::time::Duration::ZERO,
            pause_start: None,
            tick_count: 0,
            starvation_since: None,
            playback_throttled: false,
        }
    }

    fn tick(&mut self, bp: &BufferProgress) {
        self.playback_bucket.refill();
        self.preload_bucket.refill();
        self.update_adaptive_rate(bp);
        self.update_boost(bp);
        self.update_starvation_watchdog(bp);
        self.update_playback_throttle(bp);
        // Pause preload during seeks (no playback rate boost, just cooldown)
        if bp.take_seek_preload_pause() {
            self.preload_cooldown_until =
                Some(Instant::now() + std::time::Duration::from_millis(1500));
            crate::vprintln2!("[GOV]    Preload paused for seek (1.5s cooldown)");
        }
        self.update_gate(bp);
        if !self.playback_throttled {
            serve_queue(
                &mut self.playback_queue,
                &mut self.playback_bucket,
                &mut self.play_bytes,
                None,
            );
        }
        // Clear cooldown when no track is active (stop/load reset)
        if bp.total_len.load(Relaxed) == 0 {
            self.preload_cooldown_until = None;
        }
        // One head per track. Keyed on the track's own generation, never inferred from the
        // totals returning to zero: only a load passes through zero, and a crossfade
        // promotion overwrites them where they stand, which left the incoming track
        // carrying an allowance the outgoing one had already spent.
        let track_gen = bp.track_gen();
        if track_gen != self.track_gen {
            self.track_gen = track_gen;
            self.preload_head_granted = 0;
        }
        match self.preload_serve() {
            PreloadServe::Nothing => {}
            PreloadServe::Everything => {
                serve_queue(
                    &mut self.preload_queue,
                    &mut self.preload_bucket,
                    &mut self.preload_bytes,
                    None,
                );
            }
            PreloadServe::FadeHead => {
                // Served on EVERY tick, spent allowance included. Only the server can see
                // whether the front request already started, so gating the call put that
                // policy in two places and the half able to finish a part-paid request was
                // the half that stopped running. A request left unanswered holds the head of
                // the queue and stalls every preload behind it for the rest of the track.
                let allowance = bp.head_allowance();
                self.preload_head_granted += serve_queue(
                    &mut self.preload_queue,
                    &mut self.preload_bucket,
                    &mut self.preload_bytes,
                    Some(allowance.saturating_sub(self.preload_head_granted)),
                );
            }
        }
        self.emit_metrics(bp);
    }

    fn update_adaptive_rate(&mut self, bp: &BufferProgress) {
        let bitrate = bp.bitrate_bps.load(Relaxed);
        if bitrate == self.last_bitrate || self.boost_start.is_some() {
            return;
        }
        let (new_rate, new_burst) = playback_params(bitrate);
        self.playback_bucket.retune(new_rate, new_burst);
        self.saved_rate = new_rate;
        self.saved_burst = new_burst;
        if bitrate > 0 {
            crate::vprintln2!(
                "[GOV]    Adaptive rate: {:.0} KB/s (bitrate: {:.0} KB/s, {:.0}× real-time)",
                new_rate / 1024.0,
                bitrate as f64 / 1024.0,
                PLAYBACK_MULT
            );
        } else {
            crate::vprintln2!(
                "[GOV]    Adaptive rate: reset to fallback ({:.0} KB/s)",
                new_rate / 1024.0
            );
        }
        self.last_bitrate = bitrate;
    }

    fn update_boost(&mut self, bp: &BufferProgress) {
        let bitrate = bp.bitrate_bps.load(Relaxed);
        let (boost_rate, _, boost_ahead_threshold) = boost_params(bitrate);

        if bp.take_seek_boost() {
            self.enter_boost(bitrate);
            self.preload_cooldown_until =
                Some(Instant::now() + std::time::Duration::from_millis(1500));
            crate::vprintln2!(
                "[GOV]    Seek BOOST ON (rate: {:.0} KB/s, {:.0}× real-time)",
                boost_rate / 1024.0,
                if bitrate > 0 { BOOST_MULT } else { 0.0 }
            );
        } else if let Some(start) = self.boost_start {
            let ahead = bp.ahead();
            let elapsed_ms = start.elapsed().as_millis() as u64;

            if ahead >= boost_ahead_threshold {
                self.exit_boost();
                crate::vprintln2!(
                    "[GOV]    Seek BOOST OFF (threshold: {} KB ahead, {elapsed_ms}ms)",
                    ahead / 1024
                );
            } else if elapsed_ms >= BOOST_TIMEOUT_MS {
                self.exit_boost();
                crate::vprintln2!(
                    "[GOV]    Seek BOOST OFF (timeout {elapsed_ms}ms, {} KB ahead)",
                    ahead / 1024
                );
            }
        }
    }

    fn update_starvation_watchdog(&mut self, bp: &BufferProgress) {
        // Skip if already boosting (seek boost or previous starvation boost)
        if self.boost_start.is_some() {
            self.starvation_since = None;
            return;
        }

        // Only detect during active playback with an active stream
        if !bp.playback_active.load(Relaxed) {
            self.starvation_since = None;
            return;
        }
        let total_len = bp.total_len.load(Relaxed);
        if total_len == 0 {
            self.starvation_since = None;
            return;
        }

        // Download complete - no starvation possible
        let written = bp.written.load(Relaxed);
        if written >= total_len {
            self.starvation_since = None;
            return;
        }

        let ahead = bp.ahead();
        let bitrate = bp.bitrate_bps.load(Relaxed);
        let starving = if bitrate > 0 {
            (ahead as f64) < bitrate as f64 * STARVATION_AHEAD_SECS
        } else {
            ahead < STARVATION_AHEAD_FALLBACK
        };

        if starving {
            let since = self.starvation_since.get_or_insert(Instant::now());
            if since.elapsed().as_millis() as u64 >= STARVATION_DELAY_MS {
                debug_assert!(self.boost_start.is_none());
                self.enter_boost(bitrate);
                self.starvation_since = None;
                // No preload cooldown for starvation boost (unlike seek boost)
                let ahead_secs = if bitrate > 0 {
                    ahead as f64 / bitrate as f64
                } else {
                    0.0
                };
                crate::vprintln2!(
                    "[GOV]    Starvation BOOST ON (buffer: {} KB, {:.1}s ahead)",
                    ahead / 1024,
                    ahead_secs
                );
            }
        } else {
            self.starvation_since = None;
        }
    }

    fn update_playback_throttle(&mut self, bp: &BufferProgress) {
        // Don't throttle during seek boost - data is needed urgently
        if self.boost_start.is_some() {
            if self.playback_throttled {
                self.playback_throttled = false;
            }
            return;
        }
        // Don't throttle when no active stream (stopped/loading)
        if bp.total_len.load(Relaxed) == 0 {
            self.playback_throttled = false;
            return;
        }
        // Don't throttle if download is complete
        let written = bp.written.load(Relaxed);
        if written >= bp.total_len.load(Relaxed) {
            self.playback_throttled = false;
            return;
        }

        match bp.ahead_seconds() {
            Some(secs) => {
                if !self.playback_throttled && secs >= PLAYBACK_HIGH_WATER_SECS {
                    self.playback_throttled = true;
                    crate::vprintln2!("[GOV]    Playback throttled (buffer: {secs:.1}s ahead)");
                } else if self.playback_throttled && secs < PLAYBACK_LOW_WATER_SECS {
                    self.playback_throttled = false;
                    crate::vprintln2!("[GOV]    Playback resumed (buffer: {secs:.1}s ahead)");
                }
            }
            None => {
                // Bitrate unknown - fallback byte-based
                let ahead = bp.ahead();
                if !self.playback_throttled && ahead > 1_000_000 {
                    self.playback_throttled = true;
                } else if self.playback_throttled && ahead < 400_000 {
                    self.playback_throttled = false;
                }
            }
        }
    }

    fn is_preload_cooldown_active(&self) -> bool {
        self.preload_cooldown_until
            .is_some_and(|t| Instant::now() < t)
    }

    /// The whole preload policy, in one total decision. Both servers ask it rather than
    /// re-deriving it: the two cannot drift, and neither can act on a subset of the inputs.
    fn preload_serve(&self) -> PreloadServe {
        if self.boost_start.is_some() {
            return PreloadServe::Nothing;
        }
        if self.gate == PreloadGate::Active && !self.is_preload_cooldown_active() {
            return PreloadServe::Everything;
        }
        PreloadServe::FadeHead
    }

    fn enter_boost(&mut self, bitrate: u64) {
        let (boost_rate, boost_burst, _) = boost_params(bitrate);
        if self.boost_start.is_none() {
            self.saved_rate = self.playback_bucket.rate;
            self.saved_burst = self.playback_bucket.burst();
        }
        self.playback_bucket.retune(boost_rate, boost_burst);
        self.playback_bucket.tokens = self.playback_bucket.burst();
        self.boost_start = Some(Instant::now());
    }

    fn exit_boost(&mut self) {
        self.playback_bucket
            .retune(self.saved_rate, self.saved_burst);
        self.boost_start = None;
    }

    fn update_gate(&mut self, bp: &BufferProgress) {
        let new_gate = self.gate.update(bp);
        if new_gate != self.gate {
            match new_gate {
                PreloadGate::Paused => {
                    crate::vprintln2!("[GOV]    Preload PAUSED (buffer low)");
                    self.pause_start = Some(Instant::now());
                }
                PreloadGate::Active => {
                    crate::vprintln2!("[GOV]    Preload RESUMED (buffer ok)");
                    if let Some(start) = self.pause_start.take() {
                        self.pause_time += start.elapsed();
                    }
                }
            }
            self.gate = new_gate;
        }
    }

    fn emit_metrics(&mut self, bp: &BufferProgress) {
        self.tick_count += 1;
        if self.tick_count >= METRICS_INTERVAL_TICKS {
            let period = (self.tick_count as f64 * TICK_MS as f64) / 1000.0;
            let play_rate = self.play_bytes as f64 / period / 1024.0;
            let preload_rate = self.preload_bytes as f64 / period / 1024.0;
            let ahead_kb = bp.ahead() / 1024;
            let secs_str = bp
                .ahead_seconds()
                .map_or("?s".into(), |s| format!("{s:.1}s"));
            let current_pause = if self.gate == PreloadGate::Paused {
                self.pause_start.map(|s| s.elapsed()).unwrap_or_default() + self.pause_time
            } else {
                self.pause_time
            };
            let boost_str = if self.boost_start.is_some() {
                " [BOOST]"
            } else {
                ""
            };
            if self.boost_start.is_some() || play_rate > 0.0 || preload_rate > 0.0 {
                crate::vprintln3!(
                    "[GOV]    play: {:.0} KB/s | preload: {:.0} KB/s | buf: {} KB ({}) | preload: {:?} | pause: {:.1}s{}",
                    play_rate,
                    preload_rate,
                    ahead_kb,
                    secs_str,
                    self.gate,
                    current_pause.as_secs_f64(),
                    boost_str
                );
            }

            self.play_bytes = 0;
            self.preload_bytes = 0;
            self.pause_time = std::time::Duration::ZERO;
            if self.gate == PreloadGate::Paused {
                self.pause_start = Some(Instant::now());
            }
            self.tick_count = 0;
        }
    }
}

fn playback_params(bitrate: u64) -> (f64, f64) {
    if bitrate > 0 {
        (
            bitrate as f64 * PLAYBACK_MULT,
            bitrate as f64 * PLAYBACK_BURST_MULT,
        )
    } else {
        (FALLBACK_RATE, FALLBACK_BURST)
    }
}

fn boost_params(bitrate: u64) -> (f64, f64, u64) {
    if bitrate > 0 {
        (
            bitrate as f64 * BOOST_MULT,
            bitrate as f64 * BOOST_BURST_MULT,
            ((bitrate as f64 * BOOST_AHEAD_SECS) as u64).max(MIN_BOOST_AHEAD),
        )
    } else {
        (
            FALLBACK_BOOST_RATE,
            FALLBACK_BOOST_BURST,
            FALLBACK_BOOST_AHEAD,
        )
    }
}

async fn governor_loop(mut rx: mpsc::Receiver<TokenRequest>, bp: Arc<BufferProgress>) {
    let mut state = GovernorState::new();
    let mut interval = time::interval(std::time::Duration::from_millis(TICK_MS));
    interval.set_missed_tick_behavior(MissedTickBehavior::Skip);

    loop {
        tokio::select! {
            biased;
            _ = interval.tick() => state.tick(&bp),
            req = rx.recv() => match req {
                Some(r) => {
                    // Serve immediately on arrival instead of waiting for the next
                    // tick. Without this, throughput caps at one request per tick,
                    // below the 5x target for high-bitrate tracks.
                    match r.class {
                        TrafficClass::Playback => {
                            state.playback_queue.push_back(r);
                            if !state.playback_throttled {
                                state.playback_bucket.refill();
                                serve_queue(
                                    &mut state.playback_queue,
                                    &mut state.playback_bucket,
                                    &mut state.play_bytes,
                                    None,
                                );
                            }
                        }
                        TrafficClass::Preload => {
                            state.preload_queue.push_back(r);
                            // Only the unthrottled answer is worth giving on arrival. The
                            // metered one spends a budget the tick keeps; it is left to the
                            // tick (at most `TICK_MS` away) rather than accounted for twice.
                            if matches!(state.preload_serve(), PreloadServe::Everything) {
                                state.preload_bucket.refill();
                                serve_queue(
                                    &mut state.preload_queue,
                                    &mut state.preload_bucket,
                                    &mut state.preload_bytes,
                                    None,
                                );
                            }
                        }
                    }
                }
                None => {
                    drain_queue_ungoverned(&mut state.playback_queue);
                    drain_queue_ungoverned(&mut state.preload_queue);
                    return;
                }
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/bandwidth/governor.rs"]
mod tests;
