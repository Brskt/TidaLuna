use std::sync::atomic::{AtomicU32, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::device::{ExclusiveDevice, ExclusiveStream};
use super::pcm::{PcmLayout, convert_pcm_frame};
use super::{EndpointFailure, ExclusiveCommand, ExclusiveEvent, StreamStart, TAG};
use crate::player::declick::{RESYNC_SILENCE_MS, silence_frames};
use crate::player::normalization::{Normalization, TrackGains};
use crate::player::packet_failure::PacketFailure;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RenderState {
    Idle,
    Playing,
    Paused,
}

/// Whether a StartStream may open the device. The render outlives a release, and a decoder the
/// player retired can still send one. Its cancel is read at dequeue: the moment it was sent or
/// queued does not matter.
fn admits(start: &StreamStart) -> bool {
    !start.cancel.load(Relaxed)
}

/// Absolute frame index a seek/resume to `secs` corresponds to. Used as the
/// `frames_played` baseline for position reporting to stay correct after a seek.
fn position_frames(secs: f64, sample_rate: u32) -> u64 {
    if sample_rate > 0 && secs.is_finite() && secs > 0.0 {
        (secs * sample_rate as f64) as u64
    } else {
        0
    }
}

/// Event wait once the clock runs, and the ceiling for one legitimate render pass.
pub(in crate::player) const EVENT_WAIT_RUNNING_MS: u32 = 50;
/// Wait while priming, spent whole: a stopped clock drains nothing.
const EVENT_WAIT_PRIMING_MS: u32 = 5;
/// Between two looks at a paused stream's device.
const PAUSED_CHECK: Duration = Duration::from_millis(200);

/// Wall-clock accounting for the render loop: a span outlasting one event wait plus two
/// buffers is a stall. An iteration count cannot find one, saying how often the loop turned
/// and never where the time went.
struct StallProbe {
    /// Longest span treated as normal, re-derived from the negotiated buffer: a driver
    /// realigning it moves the bar too.
    threshold: Duration,
    /// Start of the open span, or `None` while the loop waits for a command on purpose.
    since: Option<Instant>,
}

impl StallProbe {
    fn new() -> Self {
        Self {
            threshold: Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS)),
            since: None,
        }
    }

    /// One full event wait plus two buffers: the longest the loop can legitimately spend
    /// between two laps is a wait that times out followed by a pass of work.
    fn retune(&mut self, buffer_frames: u32, sample_rate: u32) {
        let buffer_ms = if sample_rate == 0 {
            0
        } else {
            u64::from(buffer_frames) * 1000 / u64::from(sample_rate)
        };
        self.threshold = Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS) + 2 * buffer_ms);
    }

    fn arm(&mut self) {
        self.since = Some(Instant::now());
    }

    /// Close the span without judging it: a loop parked on an unbounded wait is not a
    /// stalled one, and measuring it would report every idle minute as a fault.
    fn park(&mut self) {
        self.since = None;
    }

    /// How long the open span has run, when that is long enough to be a stall. `None`
    /// while parked, which is what keeps an intended wait from reading as one.
    fn overrun(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.duration_since(self.since?);
        (elapsed >= self.threshold).then_some(elapsed)
    }

    fn lap(&mut self, what: &str) {
        let now = Instant::now();
        let overrun = self.overrun(now);
        self.since = Some(now);
        if let Some(elapsed) = overrun {
            crate::vprintln!(
                "{TAG} stall: {what} held the render thread {}ms (over {}ms)",
                elapsed.as_millis(),
                self.threshold.as_millis()
            );
        }
    }
}

/// [`StallProbe`] attributes spans of the render loop; this attributes the individual
/// endpoint transitions inside them, which sit in helpers reached from paths that
/// hold no probe. The bar is the loop's own event-wait ceiling: past it, a driver call is
/// already costing audio.
///
/// `what` is `Display` rather than `&str` so a label composed per call arrives as
/// `format_args!` and stays unformatted for the calls that clear the bar, which is most of them.
pub(in crate::player) fn timed_endpoint<T>(
    what: impl std::fmt::Display,
    call: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let out = call();
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS)) {
        crate::vprintln!("{TAG} endpoint {what} took {}ms", elapsed.as_millis());
    }
    out
}

struct RenderContext<S> {
    stream: Option<S>,
    buffer_size: u32,
    pcm_data: Vec<u8>,
    pcm_sample_rate: u32,
    pcm_channels: u32,
    pcm_src_bps: u32,
    pcm_duration: f64,
    write_cursor: usize,
    frames_played: u64,
    // The adopted stream's consumed counter (minted per decoder spawn):
    // credited as bytes are written to the device or discarded; the
    // decoder's sent-minus-consumed throttle stays honest even while this
    // thread is stuck opening the exclusive stream.
    consumed: Arc<AtomicU64>,
    current_stream_id: Option<u32>,
    // The load that opened the adopted stream, echoed on its transport states. Written with
    // `current_stream_id`, meaningless without one.
    opened_under: u32,
    // The adopted stream's loudness factors. Bound at adoption, not at load: until the new
    // StartStream is adopted, what plays is the previous track's tail, at its own factor.
    track_gains: TrackGains,
    // Pre-adoption transport intent (stream_id, play): a Play/Pause for a stream
    // whose probe-delayed StartStream hasn't arrived yet (FIFO makes this
    // deterministic). Every adoption consumes it: applied on id match, discarded
    // otherwise (ids never repeat).
    pending_transport: Option<(u32, bool)>,
    stream_ended: bool,
    // A live seek of the adopted stream has no answer yet: silence, with the PCM kept.
    seek_held: bool,
    last_time_report: Instant,
    state: RenderState,
    // Playing but the stream is not started yet: held until a PCM cushion
    // is buffered, keeping a seeked start from underrunning into silence (Playing loop).
    pending_start: bool,
    // Whether the device clock is running. Distinct from pending_start: a fresh
    // start defers the clock until a buffer of real PCM is pre-filled, and a
    // mid-stream underrun re-arms pending_start with the clock still running.
    client_started: bool,
    // Whether frames reached the endpoint since it was last emptied. Deducing this from
    // the paths that lead here would make a new path silently wrong, and the failure mode
    // is a refused write, not a loud one.
    endpoint_dirty: bool,
    // Frames of post-format-change resync silence the render loop still owes the
    // endpoint before real PCM, to mask the DAC PLL relock at the new rate.
    post_start_silence_remaining: u32,
    // One buffer of zeros and a reused conversion target, sized per
    // format, leaving the render loop free of allocation.
    silence_buf: Vec<u8>,
    scratch: Vec<u8>,
}

impl<S: ExclusiveStream> RenderContext<S> {
    fn new() -> Self {
        Self {
            stream: None,
            buffer_size: 0,
            pcm_data: Vec::new(),
            pcm_sample_rate: 0,
            pcm_channels: 0,
            pcm_src_bps: 0,
            pcm_duration: 0.0,
            write_cursor: 0,
            frames_played: 0,
            consumed: Arc::new(AtomicU64::new(0)),
            current_stream_id: None,
            opened_under: 0,
            track_gains: TrackGains::UNITY,
            pending_transport: None,
            stream_ended: true,
            seek_held: false,
            last_time_report: Instant::now(),
            state: RenderState::Idle,
            pending_start: false,
            client_started: false,
            endpoint_dirty: false,
            post_start_silence_remaining: 0,
            silence_buf: Vec::new(),
            scratch: Vec::new(),
        }
    }

    /// Whether the endpoint owes a flush. A running clock drains it a period at a
    /// time; only a stopped one can hand the pre-Start write a full buffer and play
    /// queued pre-seek frames on restart, and only if something reached it at all.
    fn owes_flush(&self) -> bool {
        !self.client_started && self.endpoint_dirty
    }

    fn stop_stream(&mut self) {
        if let Some(stream) = &mut self.stream {
            timed_endpoint("stop (teardown)", || stream.stop());
        }
    }

    /// Release the exclusive device on a real stop: drop the stream, let other apps have the
    /// device again, then park in Idle. The next StartStream reopens it
    /// (handle_start_stream sees `stream == None` and opens a fresh one).
    fn release_device<D: ExclusiveDevice>(&mut self, device: &mut D) {
        self.stop_stream();
        self.stream = None;
        // Discarded unplayed audio counts as consumed for the decoder's throttle.
        self.consumed.fetch_add(
            self.pcm_data.len().saturating_sub(self.write_cursor) as u64,
            Relaxed,
        );
        self.pcm_data.clear();
        self.write_cursor = 0;
        self.frames_played = 0;
        self.current_stream_id = None;
        self.pending_transport = None;
        self.stream_ended = true;
        self.client_started = false;
        // The stream was dropped above, and the frames it held went with it.
        self.endpoint_dirty = false;
        self.pending_start = false;
        self.post_start_silence_remaining = 0;
        self.state = RenderState::Idle;
        device.release();
    }

    /// Open a new stream, reset all PCM/playback state, start playback.
    /// Postconditions on an admitted Ok: pcm_data cleared, cursors zeroed, stream_id set,
    /// audio resources replaced, state = Playing, Duration + Active events sent.
    /// On Err: the event the render thread exits with.
    fn handle_start_stream<D: ExclusiveDevice<Stream = S>>(
        &mut self,
        device: &mut D,
        event_tx: &mpsc::Sender<ExclusiveEvent>,
        start: StreamStart,
    ) -> Result<(), ExclusiveEvent> {
        if !admits(&start) {
            crate::vprintln!(
                "{TAG} render: StartStream of retired stream {} refused",
                start.stream_id
            );
            return Ok(());
        }
        let StreamStart {
            sample_rate,
            channels,
            bits_per_sample,
            ..
        } = start;
        // Reuse the open stream on an unchanged format (reopening pops the DAC).
        // A format change needs a fresh one, but an exclusive stream owns the device.
        // Release the old one first (else the new open finds the device in use).
        let same_format = self.stream.is_some()
            && self.pcm_sample_rate == sample_rate
            && self.pcm_channels == channels
            && self.pcm_src_bps == bits_per_sample;
        if !same_format {
            // A stream was already open iff this is an actual format change (not the
            // first open or a reopen after release): only then is there a DAC relock to
            // mask with post-start silence.
            let had_stream = self.stream.is_some();
            self.stop_stream();
            self.stream = None;

            let stream = device.open(&start)?;

            // Sized once per format, keeping the per-period path allocation-free.
            let buffer_bytes = stream.buffer_frames() as usize
                * stream.layout().bytes_per_sample()
                * channels as usize;
            self.silence_buf = vec![0u8; buffer_bytes];
            self.scratch = Vec::with_capacity(buffer_bytes);

            self.buffer_size = stream.buffer_frames();
            self.stream = Some(stream);
            // A freshly initialized endpoint has never been written to.
            self.endpoint_dirty = false;
            // Mask the DAC PLL relock at the new rate with a resync silence (shared sizing
            // with the ASIO backend).
            self.post_start_silence_remaining = if had_stream {
                silence_frames(sample_rate, RESYNC_SILENCE_MS) as u32
            } else {
                0
            };
        } else if let Some(stream) = &mut self.stream {
            // Reusing the open stream: the clock stops either way, letting the start
            // branch below re-prime it, but only frames actually queued are worth the
            // flush that drops them.
            timed_endpoint("stop (format reuse)", || stream.stop());
            if self.endpoint_dirty {
                timed_endpoint("reset (format reuse)", || stream.flush());
                self.endpoint_dirty = false;
            }
            // Same-format reuse: continuous endpoint, no relock -> no resync silence
            // (clear any leftover from a just-prior rate change).
            self.post_start_silence_remaining = 0;
        }

        self.adopt_stream(event_tx, start);
        Ok(())
    }

    /// The adoption itself, apart from the device work `handle_start_stream` does before it:
    /// what the context holds of the stream, and the Duration and transport state it announces.
    /// Opens no device: a paused start only stops the stream already held.
    fn adopt_stream(&mut self, event_tx: &mpsc::Sender<ExclusiveEvent>, start: StreamStart) {
        let StreamStart {
            stream_id,
            opened_under,
            sample_rate,
            channels,
            bits_per_sample,
            duration_secs,
            start_secs,
            start_paused,
            consumed,
            gains,
            // Judged before the adoption, by `admits`.
            cancel: _,
        } = start;
        self.track_gains = gains;
        self.pcm_data.clear();
        self.pcm_sample_rate = sample_rate;
        self.pcm_channels = channels;
        self.pcm_src_bps = bits_per_sample;
        self.pcm_duration = duration_secs;
        self.write_cursor = 0;
        // Adopt the new stream's consumed counter; the superseded stream's cell
        // is abandoned (its decoder is cancelled at spawn time).
        self.consumed = consumed;
        self.frames_played = position_frames(start_secs, sample_rate);
        self.current_stream_id = Some(stream_id);
        self.opened_under = opened_under;
        self.stream_ended = false;
        self.seek_held = false;
        self.last_time_report = Instant::now();
        // Apply a transport command that raced ahead of this adoption (the player
        // can send Play/Pause for this stream before its probe-delayed StartStream
        // lands). Consumed on EVERY adoption: applied on id match, else discarded.
        let start_paused = match self.pending_transport.take() {
            Some((id, play)) if id == stream_id => !play,
            _ => start_paused,
        };

        let _ = event_tx.send(ExclusiveEvent::Duration {
            stream_id,
            secs: duration_secs,
        });
        // Do NOT start the clock yet: the device buffer must hold real PCM
        // first, else the tiny exclusive buffer underruns at the
        // silence->audio edge (saturation). The Playing loop pre-fills, then starts.
        self.client_started = false;
        if start_paused {
            // A paused load has an empty endpoint; arm the deferred start: Play
            // pre-fills before starting, rather than starting on empty.
            self.pending_start = true;
            self.stop_stream();
            self.state = RenderState::Paused;
            let _ = event_tx.send(ExclusiveEvent::StateChange {
                opened_under,
                state: crate::player::PlaybackState::Paused,
            });
        } else {
            self.pending_start = true;
            self.state = RenderState::Playing;
            let _ = event_tx.send(ExclusiveEvent::StateChange {
                opened_under,
                state: crate::player::PlaybackState::Active,
            });
        }
    }

    fn handle_push_pcm(&mut self, stream_id: u32, data: Vec<u8>) {
        if self.current_stream_id == Some(stream_id) {
            // Reclaim the played prefix before appending: with the decode
            // throttle this bounds pcm_data to the decode-ahead target.
            if self.write_cursor > 0 {
                self.pcm_data.drain(..self.write_cursor);
                self.write_cursor = 0;
            }
            self.pcm_data.extend_from_slice(&data);
        }
    }

    /// What a `Play` means wherever it reaches the render loop. The stream id decides first; one
    /// for a stream not yet adopted is latched for its own `StartStream`, never applied to the
    /// context currently armed.
    ///
    /// The running state is read here rather than presumed by the caller. The drain serving
    /// `Playing` loses it mid-burst whenever a `Pause` and the `Play` answering it reach one
    /// `try_recv` sweep, and a caller still holding "we are playing" reads that pair as a no-op.
    fn apply_play(&mut self, event_tx: &mpsc::Sender<ExclusiveEvent>, stream_id: u32) {
        if self.current_stream_id != Some(stream_id) {
            // Latched, NOT resumed: only the matching adoption may apply it, and an id that
            // never matches leaves playback waiting on a user action.
            crate::vprintln!(
                "{TAG} Play latched for stream {stream_id}, current is {:?}",
                self.current_stream_id
            );
            self.pending_transport = Some((stream_id, true));
            return;
        }
        if self.state == RenderState::Playing {
            return;
        }
        crate::vprintln!("{TAG} render resumed by Play (stream {stream_id})");
        // The pause armed `pending_start` and flushed a dirty endpoint: the playing loop
        // re-primes a full buffer ahead of the start rather than restarting over a stale tail.
        self.state = RenderState::Playing;
        let _ = event_tx.send(ExclusiveEvent::StateChange {
            opened_under: self.opened_under,
            state: crate::player::PlaybackState::Active,
        });
    }

    /// What a `Pause` means wherever it reaches the render loop. Stream-scoped: a stale pause
    /// from a superseded track must not stop the live stream; one for a not-yet-adopted stream
    /// is latched, making its StartStream start paused.
    fn apply_pause(&mut self, event_tx: &mpsc::Sender<ExclusiveEvent>, stream_id: u32) {
        if self.current_stream_id != Some(stream_id) {
            self.pending_transport = Some((stream_id, false));
        } else if self.state == RenderState::Playing {
            // The clock stops for real here, and `pending_start` makes
            // resume re-prime a full buffer before the start: a bare restart
            // over a stale tail saturates. A pause before the first write
            // has nothing queued, and only a tail that exists is worth a
            // flush.
            if let Some(stream) = &mut self.stream {
                timed_endpoint("stop (pause)", || stream.stop());
                if self.endpoint_dirty {
                    timed_endpoint("reset (pause)", || stream.flush());
                    self.endpoint_dirty = false;
                }
            }
            self.client_started = false;
            self.pending_start = true;
            self.state = RenderState::Paused;
            // A pause keeps the device: only a release, a shutdown or a failure gives it back.
            crate::vprintln!("{TAG} render paused, endpoint still held (stream {stream_id})");
            let _ = event_tx.send(ExclusiveEvent::StateChange {
                opened_under: self.opened_under,
                state: crate::player::PlaybackState::Paused,
            });
        }
    }

    fn handle_end_stream(&mut self, stream_id: u32) {
        if self.current_stream_id == Some(stream_id) {
            self.stream_ended = true;
        }
    }

    fn handle_hold_for_seek(&mut self, stream_id: u32) {
        if self.current_stream_id == Some(stream_id) {
            self.seek_held = true;
        }
    }

    fn handle_reset_for_seek(
        &mut self,
        event_tx: &mpsc::Sender<ExclusiveEvent>,
        stream_id: u32,
        gen_id: u32,
        start_secs: f64,
    ) {
        if self.current_stream_id != Some(stream_id) {
            // Silently dropping this looks exactly like a render thread too busy to answer,
            // and the two have opposite causes.
            crate::vprintln!(
                "{TAG} seek reset dropped: for stream {stream_id}, current is {:?}",
                self.current_stream_id
            );
            return;
        }
        // Splits the gap between the decoder's `seek to` and the return to active: this
        // line is the render side receiving it, the cushion line below is real PCM
        // resuming. Without both, that interval is one unattributed block.
        crate::vprintln!("{TAG} seek reset received at {start_secs:.1}s");
        if self.owes_flush()
            && let Some(stream) = &mut self.stream
        {
            timed_endpoint("stop (seek)", || stream.stop());
            timed_endpoint("reset (seek)", || stream.flush());
            self.endpoint_dirty = false;
        }
        // Discarded unplayed audio counts as consumed for the decoder's throttle.
        self.consumed.fetch_add(
            self.pcm_data.len().saturating_sub(self.write_cursor) as u64,
            Relaxed,
        );
        self.pcm_data.clear();
        self.write_cursor = 0;
        self.frames_played = position_frames(start_secs, self.pcm_sample_rate);
        self.stream_ended = false;
        self.seek_held = false;
        // Re-arm the cushion: the loop feeds the endpoint silence until it fills. On the
        // stopped-clock path it also holds the start back, an unfilled exclusive buffer
        // there being what made seeks saturate.
        self.pending_start = true;
        self.last_time_report = Instant::now();
        // Answer the seek from here rather than leaving it to the periodic report: that
        // report is only emitted by the playing arm; a seek taken in pause would reach
        // no convergence at all and the player would stay pinned until the next Play.
        let _ = event_tx.send(ExclusiveEvent::SeekSettled {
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
        event_tx: &mpsc::Sender<ExclusiveEvent>,
        stream_id: u32,
        gen_id: u32,
    ) {
        if self.current_stream_id != Some(stream_id) {
            return;
        }
        self.seek_held = false;
        let _ = event_tx.send(ExclusiveEvent::SeekSettled {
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
        event_tx: &mpsc::Sender<ExclusiveEvent>,
        stream_id: u32,
        error: String,
        cause: PacketFailure,
    ) {
        if self.current_stream_id != Some(stream_id) {
            return;
        }
        let _ = event_tx.send(ExclusiveEvent::DecodeFailed {
            stream_id,
            error,
            cause,
        });
    }

    /// Relay a startup death to the player. Not stream-scoped here, unlike its sibling:
    /// `current_stream_id` can only disagree on a stream never adopted, and that guard would
    /// drop every one of these. The player stamped the id that matters, and scopes it there.
    fn handle_startup_failed(
        &self,
        event_tx: &mpsc::Sender<ExclusiveEvent>,
        stream_id: u32,
        error: String,
        cause: PacketFailure,
    ) {
        let _ = event_tx.send(ExclusiveEvent::StartupFailed {
            stream_id,
            error,
            cause,
        });
    }

    /// Position backed by audible audio: clamped to the frames actually covered by
    /// buffered PCM, never reporting ahead of what can be heard on a forward seek into
    /// a still-downloading region. Every position this thread reports comes from here.
    fn reported_position_secs(&self) -> f64 {
        if self.pcm_sample_rate == 0 {
            return 0.0;
        }
        let src_bytes_per_frame = (self.pcm_src_bps / 8) as usize * self.pcm_channels as usize;
        let consumed_frames = self
            .write_cursor
            .checked_div(src_bytes_per_frame)
            .unwrap_or(0) as u64;
        let buffered_frames = self
            .pcm_data
            .len()
            .checked_div(src_bytes_per_frame)
            .unwrap_or(0) as u64;
        let baseline = self.frames_played.saturating_sub(consumed_frames);
        self.frames_played.min(baseline + buffered_frames) as f64 / self.pcm_sample_rate as f64
    }
}

pub(super) fn render_thread<D: ExclusiveDevice>(
    device_id: String,
    cmd_rx: mpsc::Receiver<ExclusiveCommand>,
    event_tx: mpsc::Sender<ExclusiveEvent>,
    gain: Arc<AtomicU32>,
    normalization: Normalization,
) {
    // The only send of an exit: a thread cannot leave with an Err that carries no event.
    if let Err(exit) = render_thread_inner::<D>(device_id, cmd_rx, &event_tx, gain, normalization) {
        let _ = event_tx.send(exit);
    }
}

fn render_thread_inner<D: ExclusiveDevice>(
    device_id: String,
    cmd_rx: mpsc::Receiver<ExclusiveCommand>,
    event_tx: &mpsc::Sender<ExclusiveEvent>,
    gain: Arc<AtomicU32>,
    normalization: Normalization,
) -> Result<(), ExclusiveEvent> {
    let mut device = D::connect(&device_id)?;
    crate::vprintln!("{TAG} render: device '{device_id}' resolved, awaiting StartStream");

    let mut ctx = RenderContext::new();
    let mut diag_logged = false;
    // Startup render-loop diagnostic (LOGS=3): classify each of the first 150
    // Playing iterations to confirm/refute a buffer underrun at startup. Cheap
    // per-iteration counters, a single dump at the end (low observer effect).
    let mut diag_it = 0u32;
    let mut diag_done = false;
    // Iterations spent waiting for the cushion, reset at each start. Sampling this curve
    // tells a steady trickle of PCM apart from one late block, which have opposite causes.
    let mut buf_it = 0u32;
    // The two early exits that skip the cushion check entirely: a render state other than
    // Playing, and an endpoint with no room. Both leave the checkpoints below silent.
    let mut idle_it = 0u32;
    let mut zero_it = 0u32;
    let mut diag_last = Instant::now();
    let mut diag_max_gap = 0u128;
    let mut diag_late = 0u32;
    let (mut diag_s, mut diag_u, mut diag_p, mut diag_f) = (0u32, 0u32, 0u32, 0u32);
    let mut diag_min_rem = usize::MAX;

    let mut stall = StallProbe::new();
    let mut looked = Instant::now();
    loop {
        // Every `continue` in the arms below lands here; this lap is what makes the
        // accounting exhaustive: a call nobody wrapped is still reported, charged to the
        // pass instead of to itself.
        stall.retune(ctx.buffer_size, ctx.pcm_sample_rate);
        stall.lap("render pass");
        match ctx.state {
            RenderState::Idle => {
                // Unbounded by design: with no stream adopted the next command can be
                // minutes away. The wait itself is excluded; only the handling of what it
                // returns is measured.
                stall.park();
                let cmd = cmd_rx.recv();
                stall.arm();
                let handler = match &cmd {
                    Ok(c) => c.label(),
                    Err(_) => "disconnect",
                };
                match cmd {
                    Ok(ExclusiveCommand::StartStream(start)) => {
                        crate::vprintln!(
                            "{TAG} render: StartStream received, opening exclusive stream"
                        );
                        ctx.handle_start_stream(&mut device, event_tx, start)?;
                    }
                    Ok(ExclusiveCommand::ReleaseDevice) => {
                        ctx.release_device(&mut device);
                    }
                    Ok(ExclusiveCommand::Shutdown) | Err(_) => break,
                    // Play/Pause come from the command thread, not the decoder, and can arrive
                    // before the probe-delayed StartStream they belong to. Idle is where that
                    // race is certain: dropping them started a track after a pause request.
                    Ok(ExclusiveCommand::Play { stream_id }) => ctx.apply_play(event_tx, stream_id),
                    Ok(ExclusiveCommand::Pause { stream_id }) => {
                        ctx.apply_pause(event_tx, stream_id)
                    }
                    // Idle is where a startup death is EXPECTED to land: the decoder gave up
                    // before the StartStream that would have left this state. Relaying it is
                    // the whole point, so it sits above the dropped group rather than in it.
                    Ok(ExclusiveCommand::StartupFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                    // The rest is decoder-sent AFTER its own StartStream (`StartupFailed` is
                    // the sole one that precedes it, hence handled just above), so one
                    // reaching idle names a stream already gone. Named rather than
                    // wildcarded, so a new variant is triaged here instead of vanishing.
                    Ok(ExclusiveCommand::PushPcm { .. })
                    | Ok(ExclusiveCommand::EndStream { .. })
                    | Ok(ExclusiveCommand::HoldForSeek { .. })
                    | Ok(ExclusiveCommand::ResetForSeek { .. })
                    | Ok(ExclusiveCommand::SeekFailed { .. })
                    | Ok(ExclusiveCommand::DecodeFailed { .. }) => {}
                }
                stall.lap(handler);
            }

            RenderState::Playing => {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    // Without a lap per command, a handler that overruns is
                    // indistinguishable from a thread blocked on a syscall.
                    let handler = cmd.label();
                    match cmd {
                        ExclusiveCommand::Play { stream_id } => ctx.apply_play(event_tx, stream_id),
                        ExclusiveCommand::Pause { stream_id } => {
                            ctx.apply_pause(event_tx, stream_id)
                        }
                        ExclusiveCommand::StartStream(start) => {
                            ctx.handle_start_stream(&mut device, event_tx, start)?;
                        }
                        ExclusiveCommand::PushPcm {
                            stream_id,
                            pcm_data: data,
                        } => ctx.handle_push_pcm(stream_id, data),
                        ExclusiveCommand::EndStream { stream_id } => {
                            ctx.handle_end_stream(stream_id)
                        }
                        ExclusiveCommand::HoldForSeek { stream_id } => {
                            ctx.handle_hold_for_seek(stream_id)
                        }
                        ExclusiveCommand::ResetForSeek {
                            stream_id,
                            gen_id,
                            start_secs,
                        } => ctx.handle_reset_for_seek(event_tx, stream_id, gen_id, start_secs),
                        ExclusiveCommand::SeekFailed { stream_id, gen_id } => {
                            ctx.handle_seek_failed(event_tx, stream_id, gen_id)
                        }
                        ExclusiveCommand::DecodeFailed {
                            stream_id,
                            error,
                            cause,
                        } => ctx.handle_decode_failed(event_tx, stream_id, error, cause),
                        ExclusiveCommand::StartupFailed {
                            stream_id,
                            error,
                            cause,
                        } => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                        ExclusiveCommand::ReleaseDevice => {
                            ctx.release_device(&mut device);
                        }
                        ExclusiveCommand::Shutdown => {
                            ctx.stop_stream();
                            return Ok(());
                        }
                    }
                    stall.lap(handler);
                }

                if ctx.state != RenderState::Playing {
                    // This `continue` skips the whole loop body: a seek waiting on a state
                    // change leaves no trace at any of the checkpoints below.
                    if idle_it.is_multiple_of(100) {
                        crate::vprintln3!(
                            "{TAG} diag: render parked it={idle_it} state={:?}",
                            ctx.state
                        );
                    }
                    idle_it += 1;
                    continue;
                }
                idle_it = 0;

                // Before the clock starts the device asks for nothing; poll briefly to
                // build the cushion. Once running it asks each period (capped).
                if let Some(stream) = &mut ctx.stream {
                    let timeout_ms = if ctx.client_started {
                        EVENT_WAIT_RUNNING_MS
                    } else {
                        EVENT_WAIT_PRIMING_MS
                    };
                    stream.wait(timeout_ms);
                }

                let mut start_clock_now = false;
                if let Some(stream) = &mut ctx.stream {
                    let available = match stream.free_frames() {
                        Ok(n) => n,
                        Err(failure) => {
                            // A broken stream may still be live: stop it before leaving.
                            if matches!(failure, EndpointFailure::Broken(_)) {
                                ctx.stop_stream();
                            }
                            return Err(failure.into());
                        }
                    };

                    if available == 0 {
                        // The other early exit that hides the cushion check: with the clock
                        // stopped nothing drains the endpoint, and this can persist.
                        if zero_it.is_multiple_of(100) {
                            crate::vprintln3!(
                                "{TAG} diag: endpoint full it={zero_it} clock_started={}",
                                ctx.client_started
                            );
                        }
                        zero_it += 1;
                        continue;
                    }
                    zero_it = 0;

                    let src_bytes_per_sample = (ctx.pcm_src_bps / 8) as usize;
                    let src_bytes_per_frame = src_bytes_per_sample * ctx.pcm_channels as usize;
                    let layout = stream.layout();
                    let dst_bytes_per_frame = layout.bytes_per_sample() * ctx.pcm_channels as usize;

                    // Post-format-change resync silence: hold the endpoint at zero while the
                    // DAC PLL relocks at the new rate. Emits silence without consuming pcm_data,
                    // delaying the track head rather than dropping it.
                    if ctx.post_start_silence_remaining > 0 {
                        stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                        ctx.endpoint_dirty = true;
                        ctx.post_start_silence_remaining = ctx
                            .post_start_silence_remaining
                            .saturating_sub(available as u32);
                        if !ctx.client_started {
                            // Pre-roll is in the endpoint; starting the clock plays it out and
                            // frees space for the next silence buffer (a device needs one
                            // written before it starts).
                            timed_endpoint("start (resync silence)", || stream.start());
                            ctx.client_started = true;
                        }
                        continue;
                    }

                    // Nothing plays or completes before the answer. A stopped clock is silent.
                    if ctx.seek_held {
                        if ctx.client_started {
                            stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                            ctx.endpoint_dirty = true;
                        }
                        continue;
                    }

                    let remaining_src_bytes = ctx.pcm_data.len().saturating_sub(ctx.write_cursor);
                    let remaining_frames = remaining_src_bytes
                        .checked_div(src_bytes_per_frame)
                        .unwrap_or(0);

                    // Cushion: hold the deferred start until half a second is buffered (or
                    // the stream ends). A fresh start just accumulates; a mid-stream
                    // underrun feeds the still-running stream silence below.
                    let buffering = ctx.pending_start
                        && !ctx.stream_ended
                        && remaining_frames < ctx.pcm_sample_rate as usize / 2;
                    if ctx.pending_start && !buffering {
                        ctx.pending_start = false;
                        // Which of the two refills this was: a seek that kept the clock
                        // running never starts anything.
                        crate::vprintln!(
                            "{TAG} cushion filled after {buf_it} passes: {remaining_frames} frames ({:.0}ms), {}{}",
                            remaining_frames as f64 * 1000.0 / ctx.pcm_sample_rate.max(1) as f64,
                            if ctx.client_started {
                                "clock already running"
                            } else {
                                "clock starting"
                            },
                            if ctx.stream_ended {
                                " (stream ended)"
                            } else {
                                ""
                            }
                        );
                        buf_it = 0;
                    }

                    if !diag_done && ctx.client_started {
                        let gap = diag_last.elapsed().as_millis();
                        diag_last = Instant::now();
                        if diag_it > 0 {
                            diag_max_gap = diag_max_gap.max(gap);
                            // Late = >1.5x the 20ms device period (a wake that
                            // risks an endpoint underrun). Scale this with the
                            // device period if it changes.
                            if gap > 30 {
                                diag_late += 1;
                            }
                        }
                        if buffering {
                            diag_s += 1;
                        } else if remaining_frames == 0 {
                            diag_u += 1;
                        } else if remaining_frames < available {
                            diag_p += 1;
                            diag_min_rem = diag_min_rem.min(remaining_frames);
                        } else {
                            diag_f += 1;
                            diag_min_rem = diag_min_rem.min(remaining_frames);
                        }
                        diag_it += 1;
                        if diag_it >= 150 {
                            diag_done = true;
                            crate::vprintln3!(
                                "{TAG} diag: startup {diag_it}it: silence={diag_s} underrun_empty={diag_u} underrun_partial={diag_p} full={diag_f} max_gap={diag_max_gap}ms late(>30ms)={diag_late} min_rem_frames={diag_min_rem}"
                            );
                        }
                    }

                    // Clock not running yet: accumulate the cushion without writing
                    // to the endpoint; the real-write path below pre-fills + starts.
                    if !ctx.client_started && (buffering || remaining_frames == 0) {
                        // Every 20th pass. The loop spins on a 5ms timeout here; logging
                        // each one would bury the capture it is meant to explain.
                        if buf_it.is_multiple_of(20) {
                            crate::vprintln3!(
                                "{TAG} diag: buffering it={buf_it} remaining={remaining_frames} frames"
                            );
                        }
                        buf_it += 1;
                        if ctx.stream_ended && remaining_frames == 0 {
                            // Stream ended before any audio decoded: complete now.
                            let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                                stream_id: ctx.current_stream_id,
                                secs: ctx.pcm_duration,
                            });
                            match ctx.current_stream_id {
                                Some(stream_id) => {
                                    let _ = event_tx.send(ExclusiveEvent::Completed(stream_id));
                                }
                                // Every path into `Playing` sets the id and every reset of it
                                // sets `Idle`, so this is a broken invariant rather than a case
                                // to fold: an unnamed completion would be charged to whichever
                                // stream is current when it lands.
                                None => {
                                    crate::verr!("{TAG} completion while Playing with no stream id")
                                }
                            }
                            ctx.stop_stream();
                            ctx.current_stream_id = None;
                            ctx.stream_ended = true;
                            ctx.state = RenderState::Idle;
                        }
                        continue;
                    }

                    if remaining_frames == 0 || buffering {
                        // A mid-stream underrun (no PCM, stream not ended): re-arm
                        // the start cushion. The next refill rebuilds a buffer
                        // before resuming, preventing a repeated stutter.
                        if remaining_frames == 0 && !ctx.stream_ended {
                            ctx.pending_start = true;
                        }
                        stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                        ctx.endpoint_dirty = true;
                        // The running-clock refill counts too: without this the cushion line
                        // reports a count only the stopped-clock path ever measured.
                        buf_it += 1;

                        if buffering || !ctx.stream_ended {
                            continue;
                        }

                        let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                            stream_id: ctx.current_stream_id,
                            secs: ctx.pcm_duration,
                        });
                        match ctx.current_stream_id {
                            Some(stream_id) => {
                                let _ = event_tx.send(ExclusiveEvent::Completed(stream_id));
                            }
                            // Same broken invariant as the drained-early branch above: loud,
                            // never folded onto whichever stream happens to be current.
                            None => {
                                crate::verr!("{TAG} completion while Playing with no stream id")
                            }
                        }

                        stream.play_out();
                        ctx.stop_stream();
                        ctx.client_started = false;
                        ctx.current_stream_id = None;
                        ctx.stream_ended = true;
                        ctx.state = RenderState::Idle;
                        continue;
                    }

                    let frames_to_write = available.min(remaining_frames);
                    let src_chunk_size = frames_to_write * src_bytes_per_frame;
                    let src_chunk =
                        &ctx.pcm_data[ctx.write_cursor..ctx.write_cursor + src_chunk_size];

                    // Live digital gain (exclusive bypasses the OS mixer), times the adopted
                    // track's loudness factor. At 1.0 the passthrough fast path stays bit-perfect.
                    let g = f32::from_bits(gain.load(Relaxed))
                        * ctx.track_gains.factor(normalization.mode());

                    let write_slice: &[u8] = if layout.is_source(ctx.pcm_src_bps) && g >= 1.0 {
                        src_chunk
                    } else {
                        convert_pcm_frame(src_chunk, ctx.pcm_src_bps, layout, g, &mut ctx.scratch);
                        &ctx.scratch
                    };

                    if !diag_logged {
                        diag_logged = true;
                        let (mut mn, mut mx) = (i16::MAX, i16::MIN);
                        if layout == PcmLayout::Int16 {
                            for s in write_slice.as_chunks::<2>().0 {
                                let v = i16::from_le_bytes(*s);
                                mn = mn.min(v);
                                mx = mx.max(v);
                            }
                        }
                        let head: Vec<String> = write_slice
                            .iter()
                            .take(8)
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        crate::vprintln3!(
                            "{TAG} diag: write src_bps={} dst={layout:?} gain={:.3} i16[{mn} {mx}] bytes=[{}]",
                            ctx.pcm_src_bps,
                            g,
                            head.join(" "),
                        );
                    }

                    // Split the pass around the endpoint write, the one call here that
                    // reaches the driver: charged to a whole pass it would be one more
                    // unattributed span.
                    stall.lap("pass up to write");
                    stream.write(write_slice)?;
                    // Set even on a dropped packet: whether frames landed is unknown, and a missed
                    // flush plays a stale tail where a needless one only costs time.
                    ctx.endpoint_dirty = true;
                    stall.lap("write");

                    ctx.write_cursor += src_chunk_size;
                    ctx.frames_played += frames_to_write as u64;
                    ctx.consumed.fetch_add(src_chunk_size as u64, Relaxed);

                    if !ctx.client_started {
                        // First real buffer is now loaded -> start the clock once
                        // the stream borrow is released (after this if-let).
                        start_clock_now = true;
                    }

                    if ctx.last_time_report.elapsed().as_millis() >= 200 {
                        let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                            stream_id: ctx.current_stream_id,
                            secs: ctx.reported_position_secs(),
                        });
                        ctx.last_time_report = Instant::now();
                    }
                }

                if start_clock_now {
                    // The endpoint is pre-filled. Start the clock, then reset the diag
                    // timer, keeping the first gap on steady-state, not the cushion poll.
                    if let Some(stream) = &mut ctx.stream {
                        timed_endpoint("start (clock)", || stream.start());
                    }
                    stall.lap("pass after write");
                    ctx.client_started = true;
                    diag_last = Instant::now();
                }
            }

            RenderState::Paused => {
                // Nothing is written during a pause: without this check the loss would show at the
                // next Play, after TIDAL has seen a list without the device. It runs by the time
                // elapsed, not on a quiet channel, which a decoder filling the cushion keeps busy.
                if looked.elapsed() >= PAUSED_CHECK {
                    looked = Instant::now();
                    if let Some(stream) = &mut ctx.stream {
                        stream.check()?;
                    }
                    stall.lap("check");
                }
                // Not measured, like the Idle arm: a paused render waits on a user action.
                stall.park();
                let cmd = cmd_rx.recv_timeout(PAUSED_CHECK);
                stall.arm();
                let handler = match &cmd {
                    Ok(c) => c.label(),
                    Err(RecvTimeoutError::Timeout) => "wait",
                    Err(RecvTimeoutError::Disconnected) => "disconnect",
                };
                match cmd {
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(ExclusiveCommand::Play { stream_id }) => {
                        // Falls through on the latched branch, like the Playing arm's Pause:
                        // an early exit would leave the probe's span open.
                        ctx.apply_play(event_tx, stream_id)
                    }
                    Ok(ExclusiveCommand::Pause { stream_id }) => {
                        ctx.apply_pause(event_tx, stream_id)
                    }
                    Ok(ExclusiveCommand::StartStream(start)) => {
                        ctx.handle_start_stream(&mut device, event_tx, start)?;
                    }
                    Ok(ExclusiveCommand::PushPcm {
                        stream_id,
                        pcm_data: data,
                    }) => ctx.handle_push_pcm(stream_id, data),
                    Ok(ExclusiveCommand::EndStream { stream_id }) => {
                        ctx.handle_end_stream(stream_id)
                    }
                    Ok(ExclusiveCommand::HoldForSeek { stream_id }) => {
                        ctx.handle_hold_for_seek(stream_id)
                    }
                    Ok(ExclusiveCommand::ResetForSeek {
                        stream_id,
                        gen_id,
                        start_secs,
                    }) => ctx.handle_reset_for_seek(event_tx, stream_id, gen_id, start_secs),
                    Ok(ExclusiveCommand::SeekFailed { stream_id, gen_id }) => {
                        ctx.handle_seek_failed(event_tx, stream_id, gen_id)
                    }
                    Ok(ExclusiveCommand::DecodeFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_decode_failed(event_tx, stream_id, error, cause),
                    Ok(ExclusiveCommand::StartupFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                    Ok(ExclusiveCommand::ReleaseDevice) => {
                        ctx.release_device(&mut device);
                    }
                    Ok(ExclusiveCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                        ctx.stop_stream();
                        return Ok(());
                    }
                }
                stall.lap(handler);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[path = "../../../tests/unit/player/exclusive/render.rs"]
mod tests;
