//! Taking a new stream: its identity, its buffers, and the rebuild that a change of format or a
//! driver reset needs.

use core::sync::atomic::{AtomicU64, Ordering};
use std::collections::VecDeque;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

use super::playback::position_frames;
use super::stream::try_open_driver;
use super::{AsioState, ControlCtx};
use crate::player::PlaybackState;
use crate::player::asio::driver::{enumerate_asio_drivers, open_candidates};
use crate::player::asio::host::{AsioEvent, CHANNELS, STREAM_RESET_REQUESTED};
use crate::player::declick::fade_out_wait_ms;

impl ControlCtx {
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
    pub(super) fn finish_rebuild(
        &mut self,
        start_paused: bool,
        event_tx: &mpsc::Sender<AsioEvent>,
    ) {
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
    pub(super) fn handle_start_stream(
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
    pub(super) fn adopt_stream_identity(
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
    pub(super) fn settle_transport(
        &mut self,
        start_paused: bool,
        event_tx: &mpsc::Sender<AsioEvent>,
    ) {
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

    /// Honor a driver `kAsioResetRequest` (flagged by `asio_message`): ASIO4ALL posts one when
    /// renegotiating its KS pin for a rate change. Rebuild once at the current rate and re-arm
    /// the deferred start; bounded by `reset_count` (a reset loop gives up to `RateUnsupported`:
    /// per-track shared, ASIO stays on). A silent dead clock is caught by the progress watchdog.
    pub(super) fn handle_reset_request(&mut self, event_tx: &mpsc::Sender<AsioEvent>) {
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
}
