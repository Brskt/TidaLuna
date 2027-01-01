mod stall;
mod thread;

pub(in crate::player) use stall::{EVENT_WAIT_RUNNING_MS, timed_endpoint};
pub(super) use thread::render_thread;

use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::Instant;

use super::device::{ExclusiveDevice, ExclusiveStream};
use super::{ExclusiveEvent, StreamStart, TAG};
use crate::player::declick::{RESYNC_SILENCE_MS, silence_frames};
use crate::player::normalization::TrackGains;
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
            // A silence still owed stays: the clock has not run that long at this rate, and the
            // DAC may be relocking under this track instead of the one it was owed to.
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

#[cfg(test)]
#[path = "../../../../tests/unit/player/exclusive/render.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/player/exclusive/render/fixture.rs"]
mod fixture;
