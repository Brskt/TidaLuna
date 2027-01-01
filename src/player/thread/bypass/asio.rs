use super::transport::Transport;
use super::{Bypass, verdict_names_current_stream};
use crate::player::asio::host::{AsioCommand, AsioEvent, AsioHandle};
use crate::player::packet_failure::PacketFailure;
use crate::player::thread::PlayerThread;
use crate::player::{ASIO_STREAM_SEQ, DeviceErrorKind, OutputMode, PlaybackState, PlayerEvent};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(super) fn tell_asio(&self, what: Transport, stream_id: u32) {
        if let Some(ref handle) = self.asio_handle {
            handle.send(match what {
                Transport::Play => AsioCommand::Play { stream_id },
                Transport::Pause => AsioCommand::Pause { stream_id },
            });
        }
    }

    /// Mirrors `spawn_exclusive_decoder`: a fresh `stream_id` makes the control thread drop
    /// the prior decoder's stale `PushPcm`; the new `StartStream` is the reset. `false`: the
    /// track is already ended (no handle, or the OS refused the thread).
    pub(super) fn spawn_asio_decoder(
        &mut self,
        buffer: crate::player::buffer::RamBuffer,
        seek_to: Option<f64>,
        start_paused: bool,
    ) -> bool {
        let Some(cmd_tx) = self.asio_handle.as_ref().map(|h| h.command_sender()) else {
            self.end_track_on_refused_decoder(seek_to);
            return false;
        };
        self.retire_bypass_reader(Bypass::Asio);
        // A fresh stream has no pending live seek; clear any stale seek-pin from a previous
        // track: its target must not pin this track's progress bar.
        self.seeking = false;
        self.seek_target = None;
        // The new stream's device is not open until its backend reports it.
        self.backend_live = false;
        // The buffer-reuse mode switch spawns this directly, bypassing handle_load: a fresh
        // stream must not inherit a stale progress-watchdog timer, which would trip at once.
        self.asio_watchdog_at = None;
        // Holds the opening position until the stream reports one: a refused open reports none,
        // and the shared replay or the next Play reads it.
        self.asio.last_pos = Some(seek_to.unwrap_or(0.0));
        // Zero asks for no seek, which nothing would answer.
        self.asio.opening_at = seek_to.filter(|secs| *secs > 0.0);
        let cancel = Arc::new(AtomicBool::new(false));
        let (seek_tx, seek_rx) = mpsc::channel::<crate::player::seek_request::SeekRequest>();
        // Minted here, beside the stream_id, rather than at any call site: one caller
        // already forgot the sibling `seeking` reset, and the callee cannot be skipped.
        let seek_gen_id = self.next_seek_gen();
        // Per-stream consumed counter for the decoder's sent-minus-consumed throttle.
        let consumed = Arc::new(AtomicU64::new(0));

        let reader = buffer.clone().with_reader_cancel(cancel.clone());
        let stream_id = ASIO_STREAM_SEQ.fetch_add(1, Relaxed) + 1;
        let opened_under = self.load_seq;
        // The committed track's, read here: every ASIO spawn, re-spawn included, funnels
        // through this one place.
        let gains = self.current_gains;
        let decoder_cancel = cancel.clone();
        // Not `thread::spawn`: a refused thread would panic here and unwind the player thread.
        let spawned = thread::Builder::new()
            .name("asio-decoder".into())
            .spawn(move || {
                if let Err(e) = crate::player::asio::host::stream_reader_to_asio(
                    reader,
                    stream_id,
                    opened_under,
                    cmd_tx,
                    decoder_cancel.clone(),
                    seek_to,
                    seek_gen_id,
                    start_paused,
                    seek_rx,
                    consumed,
                    gains,
                ) && !decoder_cancel.load(Relaxed)
                {
                    crate::vprintln!("[ASIO] Stream decode failed: {e}");
                }
            });
        if let Err(e) = spawned {
            crate::verr!("[ASIO] cannot spawn the decoder thread: {e}");
            self.end_track_on_refused_decoder(seek_to);
            return false;
        }

        // The start waits on its cushion: fetch at the boosted rate, like a far seek.
        self.governor.buffer_progress().request_seek_boost();
        // Installed once the stream exists; its events are only read by the poll, on this thread.
        self.asio.cancel = Some(cancel);
        self.asio.seek_tx = Some(seek_tx);
        self.asio.stream_id = Some(stream_id);
        self.current_buffer = Some(buffer);
        self.has_track = true;
        self.is_playing = !start_paused;
        // Playback starting ends the queued-seek window; `take_start_position` callers have
        // emptied it already. This retires the device-switch spawn path, where a seek left
        // armed would surface at the next pause and drag playback back to a stale position.
        self.user_seek_override = None;
        true
    }

    /// A release keeps ASIO mode but shuts its handle down: respawn it, one driver instance at a
    /// time. `false`: ASIO mode is off, and the shared pipeline this load falls back to is then
    /// actually played and polled.
    pub(super) fn ensure_asio_handle(&mut self) -> bool {
        if self.asio_handle.is_some() {
            return true;
        }
        // A parked switch owns the next handle: `current_device_id` still names the device the
        // user left, and the replay undoes this respawn, position included.
        if self.pending_device_switch.is_some() {
            self.is_asio_mode = false;
            crate::vprintln!("[ASIO] a device switch is parked; this load plays shared");
            return false;
        }
        if !self.reap_asio_teardown_within(super::ASIO_DRAIN_WAIT) {
            // The next devices.set re-assert re-engages ASIO (parked behind the teardown if it
            // still drains).
            self.is_asio_mode = false;
            crate::vprintln!("[ASIO] teardown still draining; this load plays shared");
            return false;
        }
        self.asio_handle = AsioHandle::spawn(
            self.exclusive_gain.clone(),
            self.normalization.clone(),
            self.current_device_id.clone(),
        );
        self.is_asio_mode = self.asio_handle.is_some();
        self.is_asio_mode
    }

    /// Any position change (forward progress or a seek landing) proves the clock ticks.
    fn anchor_asio_watchdog(&mut self, position: f64) {
        self.asio_watchdog_pos = position;
        self.asio_watchdog_at = Some(std::time::Instant::now());
    }

    pub(in crate::player::thread) fn poll_asio_events(&mut self) {
        const VIA: Bypass = Bypass::Asio;
        if !self.is_asio_mode {
            return;
        }
        // Settled after the loop: the settle drops what the arms below still read.
        let mut decode_failure: Option<(String, PacketFailure)> = None;
        // Read before the drain and acted on after it: a typed exit speaks for itself first.
        let backend_died = self.asio_handle.as_ref().is_some_and(|h| h.is_dead());
        let events = self.asio_handle.as_ref().map(|h| h.poll_events());
        for ev in events.unwrap_or_default() {
            match ev {
                AsioEvent::SeekSettled {
                    stream_id,
                    gen_id,
                    position,
                    refused,
                } => {
                    // A >=2s decoder-blocked seek landing on the pinned target trips a false
                    // RateUnsupported, hence the re-anchor. Only while the clock runs: paused, a
                    // settle proves nothing and the anchor reads as a stall on the first Play.
                    if self.on_seek_settled(VIA, stream_id, gen_id, position, refused)
                        && self.is_playing
                    {
                        self.anchor_asio_watchdog(position);
                    }
                }
                AsioEvent::TimeUpdate { stream_id, secs } => {
                    if let Some(report) = self.on_time_update(VIA, stream_id, secs)
                        && (report - self.asio_watchdog_pos).abs() > 0.05
                    {
                        self.anchor_asio_watchdog(report);
                    }
                }
                AsioEvent::DecodeFailed {
                    stream_id,
                    error,
                    cause,
                } => {
                    if self.is_live_decoder(VIA, stream_id) {
                        crate::vprintln!("[ASIO] decoder died: {error}");
                        decode_failure = Some((error, cause));
                    }
                }
                AsioEvent::StartupFailed {
                    stream_id,
                    error,
                    cause,
                } => {
                    if self.is_live_decoder(VIA, stream_id) {
                        crate::vprintln!("[ASIO] decoder never started: {error}");
                        decode_failure = Some((error, cause));
                    }
                }
                AsioEvent::StateChange {
                    opened_under,
                    state,
                } => {
                    // Arm the progress watchdog when the clock starts; disarm on pause/stop.
                    if matches!(state, PlaybackState::Active) {
                        self.anchor_asio_watchdog(self.asio.last_pos.unwrap_or(0.0));
                    } else if matches!(state, PlaybackState::Paused | PlaybackState::Stopped) {
                        self.asio_watchdog_at = None;
                    }
                    self.on_state_change(opened_under, state);
                }
                AsioEvent::Completed(stream_id) => {
                    if self.on_completed(VIA, stream_id) {
                        self.asio_watchdog_at = None;
                    }
                }
                AsioEvent::Duration { stream_id, secs } => {
                    self.on_duration(VIA, stream_id, secs);
                }
                AsioEvent::DriverNotFound => {
                    crate::vprintln!("[ASIO] No ASIO driver found, falling back to shared mode");
                    self.fall_back(VIA, DeviceErrorKind::AsioDriverNotFound);
                }
                AsioEvent::FormatUnsupported { stream_id } => {
                    // Scoped like `RateUnsupported` below: the channel-count half of this
                    // refusal reads the TRACK's channels; a superseded verdict would
                    // cancel a live decoder over a count the driver was never asked about.
                    // The sample-type half is the driver's own, and the next build re-reports it.
                    if verdict_names_current_stream(self.asio.stream_id, stream_id) {
                        crate::vprintln!(
                            "[ASIO] Driver rejects the track format, falling back to shared"
                        );
                        self.fall_back(VIA, DeviceErrorKind::AsioFormatUnsupported);
                    } else {
                        crate::vprintln!(
                            "[ASIO] format refused for superseded stream {stream_id:?} (current {:?}); the live track keeps ASIO",
                            self.asio.stream_id
                        );
                    }
                }
                AsioEvent::RateUnsupported { stream_id } => {
                    // Scoped whole, like `Completed` and `DecodeFailed` above, and unlike
                    // the exclusive twin, whose refusal takes the render thread down
                    // whichever stream it judged. No ASIO refusal does that, and acting on
                    // a superseded verdict would cancel a live decoder and demote a track
                    // the driver never refused.
                    if verdict_names_current_stream(self.asio.stream_id, stream_id) {
                        // Per-track skip: remember this track; its shared re-arm must NOT
                        // re-engage ASIO (loop), but keep ASIO on globally (no sticky clear:
                        // `AsioRateUnsupported` is not in the frontend's disable list).
                        crate::vprintln!(
                            "[ASIO] device can't clock this track's rate; this track plays shared (ASIO stays on for other rates)"
                        );
                        self.asio.skip_track = self.current_track_id.clone();
                        self.fall_back(VIA, DeviceErrorKind::AsioRateUnsupported);
                    } else {
                        crate::vprintln!(
                            "[ASIO] rate refused for superseded stream {stream_id:?} (current {:?}); the live track keeps ASIO",
                            self.asio.stream_id
                        );
                    }
                }
                AsioEvent::InitFailed(e) => {
                    crate::vprintln!("[ASIO] Init failed, falling back to shared mode: {e}");
                    self.fall_back(VIA, DeviceErrorKind::AsioInitFailed);
                }
            }
        }

        if let Some((error, cause)) = decode_failure {
            self.settle_bypass_decode_failure(error, cause);
        }

        // The control thread stopped without saying so: reaching here means a panic, every
        // typed exit reporting before returning. `is_finished` is a FACT, not a deadline, and
        // covers the two windows the watchdog cannot see (a death before `Active`, and one
        // while paused). The real-time callback stays out of reach: `extern "system"` aborts.
        if backend_died && self.asio.stream_id.is_some() {
            crate::verr!("[ASIO] control thread died; re-arming shared");
            self.fall_back(VIA, DeviceErrorKind::AsioBackendDied);
            self.asio_handle = None;
            return;
        }

        // A reader waiting on the network starves the ring, which freezes the position under a
        // healthy clock: the watchdog's 2s count from the end of the wait. A complete buffer
        // cannot wait, whatever its flag last said.
        if self.asio_watchdog_at.is_some()
            && self
                .current_buffer
                .as_ref()
                .is_some_and(|b| b.is_stalled() && !b.is_complete())
        {
            self.asio_watchdog_at = Some(std::time::Instant::now());
        }

        // Progress watchdog (a backstop): the clock reported Active but the position hasn't
        // advanced within the timeout -> the driver can't clock this track. Route it to shared
        // as a PER-TRACK skip (RateUnsupported), NOT a hard failure: a single un-clockable
        // track must never auto-disable ASIO for the whole session.
        if self.is_asio_mode
            && self.is_playing
            && !self.seeking
            && self
                .asio_watchdog_at
                .is_some_and(|a| a.elapsed() >= std::time::Duration::from_secs(2))
        {
            crate::vprintln!(
                "[ASIO] watchdog: no playback progress for 2s; this track plays shared (ASIO stays on)"
            );
            // Mirror the RateUnsupported exit: remember the track; its shared re-arm must not
            // loop back into ASIO, and emit AsioRateUnsupported (not in the frontend's disable
            // list) to keep ASIO enabled.
            self.asio.skip_track = self.current_track_id.clone();
            self.asio_watchdog_at = None;
            self.fall_back(VIA, DeviceErrorKind::AsioRateUnsupported);
        }

        if !self.is_asio_mode {
            self.asio_handle = None;
        } else if self.asio_handle.is_some() {
            // Gated on a live handle: a stale timer surviving a parked mode switch must not
            // clobber the retained-track state.
            self.release_when_idle(VIA, true);
        }
    }

    /// Reap a drained ASIO teardown and run the device switch parked behind
    /// it. The switch fires whenever the teardown slot is empty, no matter
    /// who reaped it (a load's bounded reap must not strand it), and bypasses
    /// the idempotent guards: is_asio_mode stays true for the whole drain.
    pub(in crate::player::thread) fn poll_asio_teardown(&mut self) {
        if self.asio_teardown.as_ref().is_some_and(|h| h.is_finished())
            && let Some(handle) = self.asio_teardown.take()
        {
            let _ = handle.join();
            crate::vprintln!("[ASIO] teardown: reaped");
        }
        if self.asio_teardown.is_none()
            && let Some((id, mode)) = self.pending_device_switch.take()
        {
            crate::vprintln!("[ASIO] teardown: parked switch re-dispatched");
            self.forget_refusals_of_another_device(&id);
            // The driver is gone. A mode this track cannot play would keep the current output,
            // and there is none: shared plays it, and the next track takes the mode.
            if self.is_asio_mode && self.skips_current_track(mode) {
                self.retake = Bypass::of(mode);
                self.apply_device_switch(id, OutputMode::Shared);
            } else {
                self.apply_device_switch(id, mode);
            }
        }
    }

    /// Bounded wait for a parked teardown, for paths that must respawn the
    /// driver NOW (self-heal load). False on timeout: the driver is wedged,
    /// do not double-open it.
    pub(in crate::player::thread) fn reap_asio_teardown_within(
        &mut self,
        timeout: std::time::Duration,
    ) -> bool {
        let Some(handle) = self.asio_teardown.take() else {
            return true;
        };
        let deadline = std::time::Instant::now() + timeout;
        while !handle.is_finished() {
            if std::time::Instant::now() >= deadline {
                self.asio_teardown = Some(handle);
                return false;
            }
            std::thread::sleep(std::time::Duration::from_millis(5));
        }
        let _ = handle.join();
        true
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass/asio.rs"]
mod tests;
