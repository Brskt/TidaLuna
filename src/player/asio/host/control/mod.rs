use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::{
    AsioCommand, AsioEvent, CHANNELS, StreamCtx, asio_message, sample_rate_did_change,
    stream_buffer_switch, stream_buffer_switch_time_info,
};
use crate::player::PlaybackState;
use crate::player::asio::iasio::{AsioCallbacks, AsioDriver};
use crate::player::normalization::{Normalization, TrackGains};
use crate::player::packet_failure::PacketFailure;
use playback::position_frames;

mod adopt;
mod playback;
mod stream;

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
