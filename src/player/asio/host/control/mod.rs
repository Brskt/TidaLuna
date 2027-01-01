use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::{
    AsioCommand, AsioEvent, CHANNELS, STREAM_RESET_REQUESTED, STREAM_SWITCHES, STREAM_UNDERRUNS,
    StreamCtx, asio_message, sample_rate_did_change, stream_buffer_switch,
    stream_buffer_switch_time_info,
};
use crate::player::PlaybackState;
use crate::player::asio::driver::{enumerate_asio_drivers, open_candidates};
use crate::player::asio::iasio::{AsioCallbacks, AsioDriver, ase_check};
use crate::player::declick::fade_out_wait_ms;
use crate::player::normalization::{Normalization, TrackGains};
use crate::player::packet_failure::PacketFailure;
use stream::try_open_driver;

mod stream;

/// Absolute frame index for a position in seconds, the `played_frames` baseline so
/// reporting stays correct after a seek/resume. Mirrors `exclusive::render::position_frames`.
fn position_frames(secs: f64, sample_rate: u32) -> u64 {
    if sample_rate > 0 && secs.is_finite() && secs > 0.0 {
        (secs * sample_rate as f64) as u64
    } else {
        0
    }
}

#[derive(Clone, Copy)]
enum AsioState {
    Idle,
    Playing,
    Paused,
    /// A format change is pending over a live clock: the RT is fading the old stream
    /// to silence and the run loop polls `fade_out_done` between commands, running
    /// `finish_rebuild` when it lands or `deadline` elapses. A dedicated state keeps
    /// the loop on a bounded recv: a pending rebuild can never starve behind the
    /// Idle/Paused arms' blocking `recv()`.
    Rebuilding {
        deadline: Instant,
        start_paused: bool,
    },
}

/// State owned by the ASIO control thread. Never crosses threads (created and used
/// only on that thread), and needs no `Send`.
struct ControlCtx {
    /// Shared digital gain (f32 bits), cloned into each `StreamCtx`.
    gain: Arc<AtomicU32>,
    /// The live "Normalize volume" mode, cloned into each `StreamCtx`.
    normalization: Normalization,
    /// The adopted track's loudness factors (`TrackGains::to_bits`), shared with each `StreamCtx`.
    track_gains: Arc<AtomicU64>,
    /// The adopted stream's consumed counter (minted per decoder spawn):
    /// credited as samples leave staging or are discarded, keeping the decoder's
    /// sent-minus-consumed throttle honest even while this thread is stuck
    /// opening the driver.
    consumed: Arc<AtomicU64>,
    driver: Option<AsioDriver>,
    /// The driver name the device switch asked for, when it named one at all.
    /// `None` means "whichever installed driver opens first".
    requested_driver: Option<String>,
    /// The single ring writer (the RT callback holds the matching `Consumer`).
    producer: Option<rtrb::Producer<i32>>,
    ring_capacity: usize,
    /// Decoded i32 not yet written to the ring (absorbs decode-ahead, like
    /// the exclusive render's `pcm_data`).
    staging: VecDeque<i32>,
    /// Shared with the live `StreamCtx`: bumped to drain the ring on seek/track-change.
    flush_gen: Arc<AtomicU32>,
    /// Shared with the live `StreamCtx`: real frames the RT callback has consumed.
    played_frames: Arc<AtomicU64>,
    /// Shared with the live `StreamCtx`: while true the RT callback emits silence without
    /// consuming the ring, leaving the driver clock held (device kept) during a pause.
    paused: Arc<AtomicBool>,
    /// Heap-stable callbacks struct handed to `createBuffers` (kept alive for the
    /// driver's lifetime).
    callbacks: Box<AsioCallbacks>,
    stream_id: Option<u32>,
    /// The load that opened the adopted stream, echoed on its transport states. Written with
    /// `stream_id`, meaningless without one.
    opened_under: u32,
    /// Pre-adoption transport intent `(stream_id, play)`: a Play/Pause for a
    /// stream whose probe-delayed StartStream hasn't arrived yet (FIFO makes
    /// this deterministic). Consumed only by the adoption of the matching id; an
    /// intent for a different, not-yet-adopted stream is left in place (a deferred
    /// rebuild's slow settle must not drain a later skip's intent).
    pending_transport: Option<(u32, bool)>,
    sample_rate: u32,
    channels: usize,
    frames: usize,
    duration: f64,
    /// Frame index of the stream start (from `start_secs`).
    baseline_frames: u64,
    /// `played_frames` snapshot at the last start/seek, subtracted, leaving position
    /// relative to this stream rather than the lifetime of the `played_frames` cell.
    played_offset: u64,
    stream_ended: bool,
    /// A live seek of the adopted stream has no answer yet: the RT is kept silent.
    seek_held: bool,
    pending_start: bool,
    /// When the deferred (cold) start began waiting for a cushion; bounds the wait
    /// keeping a slow/stalled decode from leaving ASIO silent forever.
    pending_since: Option<Instant>,
    client_started: bool,
    has_buffers: bool,
    /// Set when the ring first drains after EOF; completion fires after a short
    /// grace, letting the last ASIO double-buffer play out.
    drain_since: Option<Instant>,
    last_time_report: Instant,
    /// Throttle for the diagnostic status log.
    last_status: Instant,
    /// Driver-requested resets handled for the current stream; bounds a pathological reset loop
    /// (reset to 0 on each fresh `StartStream`).
    reset_count: u32,
    /// The leaked-then-reclaimed `StreamCtx` pointer (null when no stream is open).
    ctx_ptr: *mut StreamCtx,
    state: AsioState,
}

impl ControlCtx {
    fn new(
        gain: Arc<AtomicU32>,
        normalization: Normalization,
        requested_driver: Option<String>,
    ) -> Self {
        Self {
            gain,
            normalization,
            track_gains: Arc::new(AtomicU64::new(TrackGains::UNITY.to_bits())),
            consumed: Arc::new(AtomicU64::new(0)),
            driver: None,
            requested_driver,
            producer: None,
            ring_capacity: 0,
            staging: VecDeque::new(),
            flush_gen: Arc::new(AtomicU32::new(0)),
            played_frames: Arc::new(AtomicU64::new(0)),
            paused: Arc::new(AtomicBool::new(false)),
            callbacks: Box::new(AsioCallbacks {
                buffer_switch: stream_buffer_switch,
                sample_rate_did_change,
                asio_message,
                buffer_switch_time_info: stream_buffer_switch_time_info,
            }),
            stream_id: None,
            opened_under: 0,
            pending_transport: None,
            sample_rate: 0,
            channels: 0,
            frames: 0,
            duration: 0.0,
            baseline_frames: 0,
            played_offset: 0,
            stream_ended: false,
            seek_held: false,
            pending_start: false,
            pending_since: None,
            client_started: false,
            has_buffers: false,
            drain_since: None,
            last_time_report: Instant::now(),
            last_status: Instant::now(),
            reset_count: 0,
            ctx_ptr: core::ptr::null_mut(),
            state: AsioState::Idle,
        }
    }

    /// Arm the RT fade-to-silence, adopt the new stream's identity (so intervening
    /// commands target it), and hand the device rebuild to the run-loop `Rebuilding`
    /// poll, not blocking the control thread for the whole fade window.
    #[expect(clippy::too_many_arguments)]
    fn begin_deferred_rebuild(
        &mut self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        opened_under: u32,
        sample_rate: u32,
        want_channels: usize,
        duration_secs: f64,
        start_secs: f64,
        start_paused: bool,
        consumed: Arc<AtomicU64>,
    ) {
        // SAFETY: the caller checked ctx_ptr is non-null; the leaked StreamCtx stays
        // live until finish_rebuild's dispose_stream, and the RT only reads these atomics.
        let ctx = unsafe { &*self.ctx_ptr };
        ctx.fade_out.store(true, Ordering::Relaxed);
        // Deadline from the OLD (fading) stream's buffer period, computed before the
        // adoption below overwrites the format fields with the new stream's.
        let wait_ms = fade_out_wait_ms(self.frames, self.sample_rate, ctx.fade_len);
        let deadline = Instant::now() + Duration::from_millis(wait_ms);
        crate::vprintln!(
            "[ASIO] deferred rebuild armed: {}Hz -> {sample_rate}Hz (fade wait <= {wait_ms}ms, start_paused={start_paused})",
            self.sample_rate
        );
        self.adopt_stream_identity(
            event_tx,
            stream_id,
            opened_under,
            sample_rate,
            want_channels,
            duration_secs,
            start_secs,
            consumed,
        );
        self.state = AsioState::Rebuilding {
            deadline,
            start_paused,
        };
    }

    /// Finish a deferred format-change rebuild: tear the faded stream down and open the
    /// new one. The logical identity was adopted at arm time; only the device resources
    /// and the transport settle here. ASIOStop/createBuffers stay synchronous
    /// driver-paced COM on this thread (STA affinity); the deferral removes the fade
    /// wait, not the driver's own stop/rebuild cost.
    fn finish_rebuild(&mut self, start_paused: bool, event_tx: &mpsc::Sender<AsioEvent>) {
        self.dispose_stream();
        // Drop a driver reset aimed at the stream just disposed; one posted for the new
        // stream during/after build_stream below is preserved.
        STREAM_RESET_REQUESTED.store(false, Ordering::Relaxed);
        match self.build_stream(self.stream_id, self.sample_rate, self.channels) {
            Ok(opened) => {
                self.install_stream(opened, true, self.sample_rate);
                self.settle_transport(start_paused, event_tx);
            }
            Err(ev) => {
                // The error event triggers the player's Shared fallback, which
                // shuts this handle down; idle until then.
                let _ = event_tx.send(ev);
                self.state = AsioState::Idle;
            }
        }
    }

    /// A refusal reports its event first, then idles; the player's Shared fallback shuts
    /// this handle down.
    #[expect(clippy::too_many_arguments)]
    fn handle_start_stream(
        &mut self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        opened_under: u32,
        sample_rate: u32,
        channels: u32,
        duration_secs: f64,
        start_secs: f64,
        start_paused: bool,
        consumed: Arc<AtomicU64>,
    ) {
        let want_channels = (channels as usize).clamp(1, CHANNELS);

        // First stream: open the driver the switch named, else the first enumerated
        // one that opens. It persists across same-format tracks.
        if self.driver.is_none() {
            let installed = enumerate_asio_drivers();
            let candidates = open_candidates(&installed, self.requested_driver.as_deref());
            if candidates.is_empty() {
                let _ = event_tx.send(AsioEvent::DriverNotFound);
                self.state = AsioState::Idle;
                return;
            }
            let mut last_error = String::new();
            for info in candidates {
                match try_open_driver(info) {
                    Ok(driver) => {
                        self.driver = Some(driver);
                        self.has_buffers = false;
                        break;
                    }
                    Err(reason) => {
                        last_error = format!("'{}' {reason}", info.name);
                        crate::vprintln!("[ASIO] control: {last_error}");
                    }
                }
            }
            if self.driver.is_none() {
                let _ = event_tx.send(AsioEvent::InitFailed(last_error));
                self.state = AsioState::Idle;
                return;
            }
        }

        let format_changed =
            self.has_buffers && (self.sample_rate != sample_rate || self.channels != want_channels);

        // Live clock: defer teardown to the Rebuilding poll; the fade doesn't stall queued
        // commands/position; a stopped/paused clock is already silent, and the sync path is fine.
        if format_changed
            && self.client_started
            && !self.ctx_ptr.is_null()
            && !self.paused.load(Ordering::Relaxed)
        {
            self.begin_deferred_rebuild(
                event_tx,
                stream_id,
                opened_under,
                sample_rate,
                want_channels,
                duration_secs,
                start_secs,
                start_paused,
                consumed,
            );
            return;
        }

        if !self.has_buffers || format_changed {
            // Rate change tears the stream down and re-creates buffers at the new rate (RME
            // changes buffer size + channel count per rate, ruling reuse out).
            self.dispose_stream();
            match self.build_stream(Some(stream_id), sample_rate, want_channels) {
                Ok(opened) => self.install_stream(opened, format_changed, sample_rate),
                Err(ev) => {
                    let _ = event_tx.send(ev);
                    self.state = AsioState::Idle;
                    return;
                }
            }
        } else {
            // Adopting a DIFFERENT stream over a clock that never started: the ring still
            // holds the superseded stream's PCM, which would otherwise PLAY (a cold-restored
            // armed track bleeding into the next select) since maybe_start assumes a fresh
            // ring. The clock is stopped here, leaving the control thread free to drain it.
            if !self.client_started && self.stream_id != Some(stream_id) {
                self.drain_ring_leftovers();
            }
            // Reuse the open buffers; the clock stays RUNNING (continuous device hold).
            // Bump flush_gen, making the RT callback drain the previous track's audio from the
            // ring on its next tick. The control thread must NOT touch the consumer here (the
            // RT thread owns it while the clock runs); pump_ring is gated on the RT having
            // drained (local_flush_gen == flush_gen), keeping the new track's head.
            self.flush_gen.fetch_add(1, Ordering::Relaxed);
            // A resync silence or fade-in still owed stays: after a quick skip, the DAC may be
            // relocking under this track instead of the one it was owed to.
            // A Stop during cold-start pre-fill leaves reusable buffers but an idle driver.
            // Re-arm the deferred cold start, guarded on !client_started; the normal
            // reuse-while-running path can't double-start the live clock.
            if !self.client_started {
                self.pending_start = true;
                self.pending_since = Some(Instant::now());
            }
        }

        self.adopt_stream_identity(
            event_tx,
            stream_id,
            opened_under,
            sample_rate,
            want_channels,
            duration_secs,
            start_secs,
            consumed,
        );
        self.settle_transport(start_paused, event_tx);
    }

    /// Adopt a stream's logical identity: ids, format, position baseline, per-stream
    /// flags, and the decoder's throttle cell. Device resources are NOT touched, and a
    /// deferred rebuild adopts these up front; intervening commands then target the
    /// new stream by id while the old device is still fading.
    #[expect(clippy::too_many_arguments)]
    fn adopt_stream_identity(
        &mut self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        opened_under: u32,
        sample_rate: u32,
        want_channels: usize,
        duration_secs: f64,
        start_secs: f64,
        consumed: Arc<AtomicU64>,
    ) {
        self.staging.clear();
        // Adopt the new stream's consumed counter; the superseded stream's cell
        // is abandoned (its decoder is cancelled at spawn time).
        self.consumed = consumed;
        self.stream_id = Some(stream_id);
        self.opened_under = opened_under;
        self.reset_count = 0;
        self.sample_rate = sample_rate;
        self.channels = want_channels;
        self.duration = duration_secs;
        self.baseline_frames = position_frames(start_secs, sample_rate);
        self.stream_ended = false;
        self.seek_held = false;
        self.drain_since = None;
        let _ = event_tx.send(AsioEvent::Duration {
            stream_id,
            secs: duration_secs,
        });
    }

    /// Apply any latched `pending_transport` Play/Pause (see the field doc for the id-match
    /// rule), re-base position on `played_frames`, and emit the resulting Play/Paused state.
    fn settle_transport(&mut self, start_paused: bool, event_tx: &mpsc::Sender<AsioEvent>) {
        self.played_offset = self.played_frames.load(Ordering::Relaxed);
        self.last_time_report = Instant::now();
        // Consume the latched intent only on id match; a mismatch targets a different,
        // not-yet-adopted stream (a rapid second skip's StartStream can lag this settle),
        // leaving it for that stream's own adoption instead of discarding it here.
        let start_paused = match self.pending_transport {
            Some((id, play)) if self.stream_id == Some(id) => {
                self.pending_transport = None;
                !play
            }
            _ => start_paused,
        };
        self.paused
            .store(start_paused || self.seek_held, Ordering::Relaxed);
        if start_paused {
            self.state = AsioState::Paused;
            let _ = event_tx.send(AsioEvent::StateChange {
                opened_under: self.opened_under,
                state: PlaybackState::Paused,
            });
        } else {
            self.state = AsioState::Playing;
            let _ = event_tx.send(AsioEvent::StateChange {
                opened_under: self.opened_under,
                state: PlaybackState::Active,
            });
        }
    }

    fn handle_push_pcm(&mut self, stream_id: u32, samples: Vec<i32>) {
        // Only the adopted stream's PCM is staged; a superseded decoder's samples (id
        // mismatch) are dropped, starving that stale stream's ring to silence.
        if self.stream_id == Some(stream_id) {
            self.staging.extend(samples);
        }
    }

    fn handle_end_stream(&mut self, stream_id: u32) {
        if self.stream_id == Some(stream_id) {
            self.stream_ended = true;
        }
    }

    /// Silences the RT for a seek, or lets it play again unless the stream is paused.
    fn hold_for_seek(&mut self, held: bool) {
        self.seek_held = held;
        self.paused.store(
            held || matches!(self.state, AsioState::Paused),
            Ordering::Relaxed,
        );
    }

    fn handle_reset_for_seek(
        &mut self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        gen_id: u32,
        start_secs: f64,
    ) {
        if self.stream_id != Some(stream_id) {
            return;
        }
        // Re-base the position and flush stale pre-seek audio. While the clock runs the RT
        // callback drains the ring on the flush_gen bump; while it is stopped (cold/paused) the
        // RT never ticks, and the ring is rebuilt below to evict any already-pumped pre-seek PCM.
        // Mid-rebuild the old ring is left alone: it is mid-fade (a drain would cut the ramp
        // straight to zero, the exact click the fade prevents) and finish_rebuild disposes
        // it wholesale anyway.
        if !matches!(self.state, AsioState::Rebuilding { .. }) {
            self.flush_gen.fetch_add(1, Ordering::Relaxed);
        }
        // Discarded staging counts as consumed, else the throttle would hold
        // the never-played remainder against the decoder forever.
        self.consumed
            .fetch_add(self.staging.len() as u64, Ordering::Relaxed);
        self.staging.clear();
        self.baseline_frames = position_frames(start_secs, self.sample_rate);
        self.played_offset = self.played_frames.load(Ordering::Relaxed);
        self.stream_ended = false;
        self.drain_since = None;
        // After the flush bump above: released before it, the RT would play the old ring.
        self.hold_for_seek(false);

        // Clock stopped: the RT can't drain. Rebuild the ring to evict any pre-seek PCM
        // already pumped into it, then adopt the flush generation on the RT side (else the
        // resume/maybe_start reconcile would mark the stale ring as seen and play it).
        if !self.client_started && !self.ctx_ptr.is_null() {
            let (producer, consumer) = rtrb::RingBuffer::<i32>::new(self.ring_capacity);
            self.producer = Some(producer);
            // SAFETY: client_started == false means the driver clock was never started, and no
            // RT callback is touching the consumer; safe to replace it and the local flush gen.
            unsafe {
                *(*self.ctx_ptr).consumer.get() = consumer;
                (*self.ctx_ptr)
                    .local_flush_gen
                    .store(self.flush_gen.load(Ordering::Relaxed), Ordering::Relaxed);
            }
        }
        // Answer the seek from here rather than leaving it to the periodic report: that
        // report is only emitted by the playing arm; a seek taken in pause would reach
        // no convergence at all and the player would stay pinned until the next Play.
        let _ = event_tx.send(AsioEvent::SeekSettled {
            stream_id,
            gen_id,
            position: start_secs,
            refused: false,
        });
    }

    /// The decoder refused the seek. Answer anyway: an unanswered seek leaves the player
    /// pinned on a target nothing will ever converge to, for the rest of the track. The
    /// position is computed here rather than left to the player, whose own copy still
    /// holds the optimistic target the dispatch wrote before this refusal was known.
    fn handle_seek_failed(
        &mut self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        gen_id: u32,
    ) {
        if self.stream_id != Some(stream_id) {
            return;
        }
        self.hold_for_seek(false);
        let _ = event_tx.send(AsioEvent::SeekSettled {
            stream_id,
            gen_id,
            position: self.reported_position_secs(),
            refused: true,
        });
    }

    /// Relay a decoder death to the player. Stream-scoped like the seek answers: a
    /// superseded decoder dying must not retire the track that replaced it.
    fn handle_decode_failed(
        &self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        error: String,
        cause: PacketFailure,
    ) {
        if self.stream_id != Some(stream_id) {
            return;
        }
        let _ = event_tx.send(AsioEvent::DecodeFailed {
            stream_id,
            error,
            cause,
        });
    }

    /// Relay a startup death to the player. Deliberately NOT stream-scoped here, unlike
    /// its sibling: `self.stream_id` can only disagree, because this stream was never
    /// adopted, and reusing that guard would drop every one of these. The player judges the
    /// report against its own stream id, stamped before it can poll this event.
    fn handle_startup_failed(
        &self,
        event_tx: &mpsc::Sender<AsioEvent>,
        stream_id: u32,
        error: String,
        cause: PacketFailure,
    ) {
        let _ = event_tx.send(AsioEvent::StartupFailed {
            stream_id,
            error,
            cause,
        });
    }

    /// Baseline plus the frames the RT callback has actually played, clamped to the
    /// track duration. Every position this thread reports comes from here; the counters
    /// only move on a confirmed transition, making it truthful while paused too.
    fn reported_position_secs(&self) -> f64 {
        let played = self
            .played_frames
            .load(Ordering::Relaxed)
            .saturating_sub(self.played_offset);
        let mut pos = (self.baseline_frames + played) as f64 / self.sample_rate.max(1) as f64;
        if self.duration > 0.0 {
            pos = pos.min(self.duration);
        }
        pos
    }

    fn resume(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
        if !self.has_buffers {
            return;
        }
        self.state = AsioState::Playing;
        // Resume-from-pause finds the clock already running (continuous hold) and just clears
        // `paused` here; only a cold start (first play) reaches driver.start() below.
        self.paused.store(self.seek_held, Ordering::Relaxed);
        // Restart the clock directly (NOT via maybe_start's cushion wait): the ring
        // still holds pre-pause data, and even if a seek/slow decode left it low, a
        // brief underrun beats resuming into permanent silence waiting on a cushion
        // that may never fill.
        if !self.client_started {
            self.pending_start = false;
            self.pending_since = None;
            // Adopt the current flush generation on the RT side before starting the clock: a
            // flush_gen bump from a paused initial-seek was never seen by the (stopped) RT, so
            // the first callback would drain the ring, which here holds the correct post-seek
            // audio, not stale pre-seek audio.
            if !self.ctx_ptr.is_null() {
                let cur_gen = self.flush_gen.load(Ordering::Relaxed);
                // SAFETY: ctx_ptr is the leaked StreamCtx, live until dispose_stream; the
                // clock is stopped here (client_started==false), leaving no RT callback to race this.
                unsafe {
                    (*self.ctx_ptr)
                        .local_flush_gen
                        .store(cur_gen, Ordering::Relaxed);
                }
            }
            if let Some(ref driver) = self.driver {
                // SAFETY: live driver with buffers created; ASIOStart restarts the clock.
                if let Err(e) = ase_check(unsafe { driver.start() }) {
                    let _ = event_tx.send(AsioEvent::InitFailed(format!(
                        "ASIOStart (resume) failed: {e}"
                    )));
                    self.dispose_stream();
                    self.state = AsioState::Idle;
                    return;
                }
            }
            self.client_started = true;
            self.last_time_report = Instant::now();
            crate::vprintln!("[ASIO] control: resumed");
        }
        let _ = event_tx.send(AsioEvent::StateChange {
            opened_under: self.opened_under,
            state: PlaybackState::Active,
        });
    }

    /// Write staged samples into the ring until the ring is full or staging empties.
    fn pump_ring(&mut self) {
        // While the clock is running and an RT flush is still pending, do NOT write: the RT
        // callback drains the ring once when it observes a flush_gen bump (track-change /
        // seek) then sets local_flush_gen. Writing the new track's head before that drain
        // would feed it into the drain and lose it. Gated on `client_started`; a paused
        // cold-start load (clock not yet started, RT never advances local_flush_gen) still
        // fills the ring; the resume reconcile prevents that ring from being drained.
        if self.client_started && !self.ctx_ptr.is_null() {
            let want = self.flush_gen.load(Ordering::Relaxed);
            // SAFETY: ctx_ptr is the live leaked StreamCtx (valid until dispose_stream);
            // local_flush_gen is the RT's while the clock runs, which it does here (Relaxed).
            let seen = unsafe { (*self.ctx_ptr).local_flush_gen.load(Ordering::Relaxed) };
            if seen != want {
                return;
            }
        }
        let Some(producer) = self.producer.as_mut() else {
            return;
        };
        while !self.staging.is_empty() {
            let free = producer.slots();
            if free == 0 {
                break;
            }
            let n = free.min(self.staging.len());
            let Ok(chunk) = producer.write_chunk_uninit(n) else {
                break;
            };
            let written = chunk.fill_from_iter(self.staging.iter().copied().take(n));
            self.staging.drain(..written);
            // Ring entries count as consumed for the throttle: the ring bounds
            // itself by capacity, leaving only channel + staging to need the credit.
            self.consumed.fetch_add(written as u64, Ordering::Relaxed);
            if written == 0 {
                break;
            }
        }
    }

    /// Once the pre-fill cushion is buffered, start the driver clock (deferred to keep the
    /// first callbacks from underrunning, as the exclusive render defers its own).
    fn maybe_start(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
        if !self.pending_start || self.driver.is_none() {
            return;
        }
        let buffered = self
            .producer
            .as_ref()
            .map_or(0, |p| self.ring_capacity.saturating_sub(p.slots()));
        let cushion = self.frames * self.channels * 4;
        // Bound the cushion wait: a slow/stalled decode (network) must not leave ASIO
        // silent forever. After the timeout, start anyway and accept a brief underrun.
        let timed_out = self
            .pending_since
            .is_some_and(|t| t.elapsed() > Duration::from_millis(750));
        let ready =
            buffered >= cushion || (self.stream_ended && self.staging.is_empty()) || timed_out;
        if !ready {
            return;
        }
        // Same reconcile as `resume`: an auto-play cold start with an initial seek bumped
        // flush_gen while the clock was stopped. Adopt it before starting or the first
        // callback would drain the (correct) post-seek cushion.
        if !self.ctx_ptr.is_null() {
            let cur_gen = self.flush_gen.load(Ordering::Relaxed);
            // SAFETY: ctx_ptr is the leaked StreamCtx, live until dispose_stream; the clock is
            // stopped here (pending_start, client not started), leaving no RT callback to race this.
            unsafe {
                (*self.ctx_ptr)
                    .local_flush_gen
                    .store(cur_gen, Ordering::Relaxed);
            }
        }
        if let Some(ref driver) = self.driver {
            // SAFETY: createBuffers installed our callbacks + STREAM_CTX, and the ring
            // holds a pre-fill cushion (or we timed out waiting for one).
            if let Err(e) = ase_check(unsafe { driver.start() }) {
                let _ = event_tx.send(AsioEvent::InitFailed(format!("ASIOStart failed: {e}")));
                self.dispose_stream();
                self.pending_start = false;
                self.pending_since = None;
                self.state = AsioState::Idle;
                return;
            }
        }
        self.client_started = true;
        self.pending_start = false;
        self.pending_since = None;
        self.last_time_report = Instant::now();
        if timed_out && buffered < cushion {
            crate::vprintln!("[ASIO] control: started early ({buffered} cushioned, decode slow)");
        } else {
            crate::vprintln!("[ASIO] control: started ({buffered} samples cushioned)");
        }
    }

    fn maybe_time_update(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
        if !self.client_started || self.last_time_report.elapsed().as_millis() < 200 {
            return;
        }
        let _ = event_tx.send(AsioEvent::TimeUpdate {
            stream_id: self.stream_id,
            secs: self.reported_position_secs(),
        });
        self.last_time_report = Instant::now();
    }

    /// Complete the track once EOF is reached, staging is drained, and the ring has
    /// emptied, after a short grace that lets the last ASIO double-buffer play out.
    fn maybe_complete(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
        // A held seek can still land and un-end the stream.
        if !self.stream_ended || self.seek_held || !self.staging.is_empty() || !self.client_started
        {
            return;
        }
        let drained = self
            .producer
            .as_ref()
            .is_none_or(|p| p.slots() >= self.ring_capacity);
        if !drained {
            self.drain_since = None;
            return;
        }
        match self.drain_since {
            Some(since) if since.elapsed() >= Duration::from_millis(120) => {
                // Keep the clock running (continuous hold); the RT emits silence until the
                // next track. flush_gen drops the last drained buffer.
                self.flush_gen.fetch_add(1, Ordering::Relaxed);
                let _ = event_tx.send(AsioEvent::TimeUpdate {
                    stream_id: self.stream_id,
                    secs: self.duration,
                });
                let completed_id = self.stream_id.unwrap_or(0);
                let _ = event_tx.send(AsioEvent::Completed(completed_id));
                self.stream_id = None;
                self.stream_ended = false;
                self.drain_since = None;
                self.state = AsioState::Idle;
            }
            Some(_) => {}
            None => self.drain_since = Some(Instant::now()),
        }
    }

    /// Dispatch one command; returns true when the thread should exit (Shutdown).
    fn dispatch(&mut self, cmd: AsioCommand, event_tx: &mpsc::Sender<AsioEvent>) -> bool {
        match cmd {
            AsioCommand::StartStream {
                stream_id,
                opened_under,
                sample_rate,
                channels,
                duration_secs,
                start_secs,
                start_paused,
                consumed,
                cancel,
                gains,
            } => {
                // A retired decoder's StartStream can follow its successor's: refused before it
                // reaches the gains or a pending rebuild.
                if cancel.load(Ordering::Relaxed) {
                    crate::vprintln!(
                        "[ASIO] control: StartStream of retired stream {stream_id} refused"
                    );
                    return false;
                }
                // Every adoption below, deferred or not, plays the new track: its factor
                // applies from here. At most one buffer of the old ring meets it before the
                // RT drains on the new flush generation.
                self.track_gains.store(gains.to_bits(), Ordering::Relaxed);
                if let AsioState::Rebuilding { deadline, .. } = self.state {
                    // Latest-wins supersede: a rebuild is already pending on the fading
                    // old stream. Re-target its adopted identity and keep the armed
                    // fade + deadline; the single finish_rebuild then builds straight
                    // at the newest format (no second fade, no second build).
                    let want_channels = (channels as usize).clamp(1, CHANNELS);
                    self.adopt_stream_identity(
                        event_tx,
                        stream_id,
                        opened_under,
                        sample_rate,
                        want_channels,
                        duration_secs,
                        start_secs,
                        consumed,
                    );
                    self.state = AsioState::Rebuilding {
                        deadline,
                        start_paused,
                    };
                } else {
                    self.handle_start_stream(
                        event_tx,
                        stream_id,
                        opened_under,
                        sample_rate,
                        channels,
                        duration_secs,
                        start_secs,
                        start_paused,
                        consumed,
                    );
                }
            }
            AsioCommand::PushPcm { stream_id, samples } => self.handle_push_pcm(stream_id, samples),
            AsioCommand::EndStream { stream_id } => self.handle_end_stream(stream_id),
            AsioCommand::HoldForSeek { stream_id } => {
                if self.stream_id == Some(stream_id) {
                    self.hold_for_seek(true);
                }
            }
            AsioCommand::ResetForSeek {
                stream_id,
                gen_id,
                start_secs,
            } => self.handle_reset_for_seek(event_tx, stream_id, gen_id, start_secs),
            AsioCommand::SeekFailed { stream_id, gen_id } => {
                self.handle_seek_failed(event_tx, stream_id, gen_id)
            }
            AsioCommand::DecodeFailed {
                stream_id,
                error,
                cause,
            } => self.handle_decode_failed(event_tx, stream_id, error, cause),
            AsioCommand::StartupFailed {
                stream_id,
                error,
                cause,
            } => self.handle_startup_failed(event_tx, stream_id, error, cause),
            AsioCommand::Play { stream_id } => {
                // Stream-scoped, like PushPcm/EndStream/Completed: a stale Play from a
                // superseded track (the stop->load->play storm) must not resume the wrong
                // stream over the live one.
                if matches!(self.state, AsioState::Rebuilding { .. }) {
                    // Mid-rebuild: latch the intent; settle_transport applies it once this id adopts.
                    self.pending_transport = Some((stream_id, true));
                } else if self.stream_id == Some(stream_id)
                    && matches!(self.state, AsioState::Paused)
                {
                    self.resume(event_tx);
                } else if self.stream_id != Some(stream_id) {
                    // Pre-adoption: this stream's probe-delayed StartStream hasn't
                    // landed yet. Latch the intent; its adoption applies it.
                    self.pending_transport = Some((stream_id, true));
                }
            }
            AsioCommand::Pause { stream_id } => {
                // A stale Pause from the previous track's stop, landing AFTER this track's Play,
                // would re-pause the running clock and wedge the RT in permanent silence
                // (played=0, never underruns). Drop it unless it targets the live stream.
                if matches!(self.state, AsioState::Rebuilding { .. }) {
                    // Mid-rebuild: latch the intent; settle_transport applies it once this id adopts.
                    self.pending_transport = Some((stream_id, false));
                } else if self.stream_id == Some(stream_id)
                    && matches!(self.state, AsioState::Playing)
                {
                    // Hold the clock (KS-exclusive device kept); the RT emits silence while
                    // `paused` is set instead of ASIOStop-ing (which would free the device).
                    self.paused.store(true, Ordering::Relaxed);
                    self.state = AsioState::Paused;
                    let _ = event_tx.send(AsioEvent::StateChange {
                        opened_under: self.opened_under,
                        state: PlaybackState::Paused,
                    });
                } else if self.stream_id != Some(stream_id) {
                    // Pre-adoption pause (e.g. clicked during an auto-play arm):
                    // latch it, making the adoption start paused instead of dropping it.
                    self.pending_transport = Some((stream_id, false));
                }
            }
            AsioCommand::Shutdown => {
                // This span is what a synchronous join would cost its caller.
                let began = std::time::Instant::now();
                self.teardown();
                crate::vprintln!(
                    "[ASIO] teardown: drained in {:.2}ms",
                    began.elapsed().as_secs_f64() * 1000.0
                );
                return true;
            }
        }
        false
    }

    fn run(&mut self, cmd_rx: mpsc::Receiver<AsioCommand>, event_tx: mpsc::Sender<AsioEvent>) {
        loop {
            match self.state {
                AsioState::Idle => match cmd_rx.recv() {
                    Ok(cmd) => {
                        if self.dispatch(cmd, &event_tx) {
                            return;
                        }
                    }
                    Err(_) => {
                        self.teardown();
                        return;
                    }
                },
                AsioState::Paused => {
                    match cmd_rx.recv() {
                        Ok(cmd) => {
                            if self.dispatch(cmd, &event_tx) {
                                return;
                            }
                        }
                        Err(_) => {
                            self.teardown();
                            return;
                        }
                    }
                    // Keep the ring topped while paused, making resume glitch-free.
                    self.handle_reset_request(&event_tx);
                    self.pump_ring();
                }
                AsioState::Playing => {
                    // Block briefly for a command, then drain any backlog.
                    match cmd_rx.recv_timeout(Duration::from_millis(4)) {
                        Ok(cmd) => {
                            if self.dispatch(cmd, &event_tx) {
                                return;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            self.teardown();
                            return;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        if self.dispatch(cmd, &event_tx) {
                            return;
                        }
                    }
                    if !matches!(self.state, AsioState::Playing) {
                        continue;
                    }
                    self.pump_ring();
                    self.handle_reset_request(&event_tx);
                    self.maybe_start(&event_tx);
                    self.maybe_time_update(&event_tx);
                    self.maybe_complete(&event_tx);
                    self.log_status();
                }
                AsioState::Rebuilding { .. } => {
                    // Same bounded cadence as Playing, keeping queued commands flowing
                    // while the RT fades. The Playing helpers stay off: until
                    // finish_rebuild, self.* mixes the adopted (new) identity with the
                    // old fading device, and pump_ring would feed the new track's head
                    // into the dying ring.
                    match cmd_rx.recv_timeout(Duration::from_millis(4)) {
                        Ok(cmd) => {
                            if self.dispatch(cmd, &event_tx) {
                                return;
                            }
                        }
                        Err(mpsc::RecvTimeoutError::Disconnected) => {
                            self.teardown();
                            return;
                        }
                        Err(mpsc::RecvTimeoutError::Timeout) => {}
                    }
                    while let Ok(cmd) = cmd_rx.try_recv() {
                        if self.dispatch(cmd, &event_tx) {
                            return;
                        }
                    }
                    // Re-read: a superseding StartStream may have replaced the variant's
                    // fields (same deadline, newer start_paused).
                    let AsioState::Rebuilding {
                        deadline,
                        start_paused,
                    } = self.state
                    else {
                        continue;
                    };
                    let fade_done = self.ctx_ptr.is_null() || {
                        // SAFETY: ctx_ptr is the live leaked StreamCtx (valid until
                        // finish_rebuild's dispose_stream); the RT stores this atomic.
                        unsafe { (*self.ctx_ptr).fade_out_done.load(Ordering::Relaxed) }
                    };
                    if fade_done || Instant::now() >= deadline {
                        crate::vprintln!(
                            "[ASIO] deferred rebuild: finishing ({})",
                            if fade_done {
                                "fade complete"
                            } else {
                                "deadline elapsed"
                            }
                        );
                        self.finish_rebuild(start_paused, &event_tx);
                    }
                }
            }
        }
    }

    /// Honor a driver `kAsioResetRequest` (flagged by `asio_message`): ASIO4ALL posts one when
    /// renegotiating its KS pin for a rate change. Rebuild once at the current rate and re-arm
    /// the deferred start; bounded by `reset_count` (a reset loop gives up to `RateUnsupported`:
    /// per-track shared, ASIO stays on). A silent dead clock is caught by the progress watchdog.
    fn handle_reset_request(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
        if !STREAM_RESET_REQUESTED.swap(false, Ordering::Relaxed) {
            return;
        }
        if self.driver.is_none() || !self.has_buffers {
            return;
        }
        self.reset_count += 1;
        if self.reset_count > 4 {
            crate::vprintln!(
                "[ASIO] reset/rebuild gave up (>4); this track plays shared (ASIO stays on)"
            );
            let _ = event_tx.send(AsioEvent::RateUnsupported {
                stream_id: self.stream_id,
            });
            self.dispose_stream();
            self.state = AsioState::Idle;
            return;
        }
        crate::vprintln!(
            "[ASIO] driver requested reset; rebuilding stream at {} Hz (#{})",
            self.sample_rate,
            self.reset_count
        );
        let sr = self.sample_rate;
        let ch = self.channels;
        // The old ring still holds the decoded-but-unplayed head (up to a full ring).
        // dispose_stream would drop it while pump_ring refills from staging's current
        // point, desyncing the reported position from the audible content. Drain it
        // back (stops the clock, making the position snapshot below exact) and re-queue it.
        let leftovers = self.drain_ring_leftovers();
        // Preserve the audible position across the rebuild. build_stream mints a fresh,
        // zeroed played_frames counter; without carrying the current position forward the
        // reported time freezes at the old baseline (new counter - stale offset saturates
        // to 0), which also trips the progress watchdog into a needless shared fallback.
        let cur_pos_frames = self.baseline_frames.saturating_add(
            self.played_frames
                .load(Ordering::Relaxed)
                .saturating_sub(self.played_offset),
        );
        // A reset right after a rate change restarts the clock the resync silence was covering.
        // SAFETY: ctx_ptr is null or the live StreamCtx, freed by the dispose below at the earliest.
        let resync_owed = unsafe { self.ctx_ptr.as_ref() }
            .is_some_and(|c| c.intro_silence.load(Ordering::Relaxed) > 0);
        self.dispose_stream();
        match self.build_stream(self.stream_id, sr, ch) {
            Ok(opened) => {
                self.install_stream(opened, resync_owed, sr);
                // Re-queue the drained head in front of whatever staging held: the new
                // ring then refills starting exactly at the audible position the rebase
                // below reports, keeping content and clock aligned.
                if !leftovers.is_empty() {
                    let mut restored = VecDeque::from(leftovers);
                    restored.append(&mut self.staging);
                    self.staging = restored;
                }
                // Re-base onto the fresh (zeroed) counter, letting position continue from the
                // pre-reset point instead of jumping back to the stream start.
                self.baseline_frames = cur_pos_frames;
                self.played_offset = self.played_frames.load(Ordering::Relaxed);
            }
            Err(ev) => {
                let _ = event_tx.send(ev);
                self.state = AsioState::Idle;
            }
        }
    }

    /// Diagnostic: periodically dump ring/staging/playback state; a mid-playback
    /// silence can be classified (ring-starved vs stopped callback vs premature completion).
    fn log_status(&mut self) {
        if self.last_status.elapsed() < Duration::from_secs(1) {
            return;
        }
        self.last_status = Instant::now();
        let ring_used = self
            .producer
            .as_ref()
            .map_or(0, |p| self.ring_capacity.saturating_sub(p.slots()));
        let intro = if self.ctx_ptr.is_null() {
            0
        } else {
            // SAFETY: ctx_ptr is the live leaked StreamCtx (valid until dispose_stream); the RT
            // only decrements intro_silence, read here (Relaxed) for the diagnostic.
            unsafe { (*self.ctx_ptr).intro_silence.load(Ordering::Relaxed) }
        };
        crate::vprintln!(
            "[ASIO] status: ring={}/{} staging={} played={} underruns={} switches={} paused={} intro={} ended={} started={}",
            ring_used,
            self.ring_capacity,
            self.staging.len(),
            self.played_frames.load(Ordering::Relaxed),
            STREAM_UNDERRUNS.load(Ordering::Relaxed),
            STREAM_SWITCHES.load(Ordering::Relaxed),
            self.paused.load(Ordering::Relaxed),
            intro,
            self.stream_ended,
            self.client_started,
        );
    }
}

pub(super) fn control_thread(
    gain: Arc<AtomicU32>,
    normalization: Normalization,
    requested_driver: Option<String>,
    cmd_rx: mpsc::Receiver<AsioCommand>,
    event_tx: mpsc::Sender<AsioEvent>,
) {
    ControlCtx::new(gain, normalization, requested_driver).run(cmd_rx, event_tx);
}

#[cfg(test)]
#[path = "../../../../../tests/unit/player/asio/host/control.rs"]
mod tests;
