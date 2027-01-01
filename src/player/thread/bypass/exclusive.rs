use super::{Bypass, verdict_names_current_stream};
use crate::player::exclusive::feeder::stream_reader_to_exclusive;
use crate::player::exclusive::{EndpointFailure, ExclusiveEvent, TAG};
use crate::player::packet_failure::PacketFailure;
use crate::player::thread::PlayerThread;
use crate::player::{
    DeviceErrorKind, EXCLUSIVE_STREAM_SEQ, MediaErrorCode, PlaybackState, PlayerEvent,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// A device that would not open while nothing played left no render behind: a new render is
    /// spawned. `false`: the OS refused the thread, and the mode is off.
    pub(super) fn ensure_exclusive_handle(&mut self) -> bool {
        match self.current_device_id.clone() {
            Some(id) if self.exclusive_handle.is_none() => self.spawn_exclusive(&id),
            _ => true,
        }
    }

    /// A fresh `stream_id` makes the render drop the prior decoder's stale PushPcm. No `Stop`
    /// (it emits `Stopped`, which clears the host-side track); the new `StartStream` is the
    /// reset. `false`: the track is already ended (no handle, or the OS refused the thread).
    pub(super) fn spawn_exclusive_decoder(
        &mut self,
        buffer: crate::player::buffer::RamBuffer,
        seek_to: Option<f64>,
        start_paused: bool,
    ) -> bool {
        let Some(cmd_tx) = self.exclusive_handle.as_ref().map(|h| h.command_sender()) else {
            self.end_track_on_refused_decoder(seek_to);
            return false;
        };
        self.retire_bypass_reader(Bypass::Exclusive);
        // Holds the opening position until the stream reports one: a refused open reports none,
        // and the shared replay or the next Play reads it.
        self.exclusive.last_pos = Some(seek_to.unwrap_or(0.0));
        // The new stream's device is not open until its backend reports it.
        self.backend_live = false;
        let cancel = Arc::new(AtomicBool::new(false));
        let (seek_tx, seek_rx) = mpsc::channel::<crate::player::seek_request::SeekRequest>();
        // Minted here, beside the stream_id, rather than at any call site: one caller
        // already forgot the sibling `seeking` reset, and the callee cannot be skipped.
        let seek_gen_id = self.next_seek_gen();
        // Per-stream consumed counter for the decoder's sent-minus-consumed throttle.
        let consumed = Arc::new(AtomicU64::new(0));

        let reader = buffer.clone().with_reader_cancel(cancel.clone());
        let stream_id = EXCLUSIVE_STREAM_SEQ.fetch_add(1, Relaxed) + 1;
        let opened_under = self.load_seq;
        // The committed track's, read here: every exclusive spawn, re-spawn included, funnels
        // through this one place.
        let gains = self.current_gains;
        let decoder_cancel = cancel.clone();
        // Not `thread::spawn`: a refused thread would panic here and unwind the player thread.
        let spawned = thread::Builder::new()
            .name("exclusive-decoder".into())
            .spawn(move || {
                if let Err(e) = stream_reader_to_exclusive(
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
                    crate::vprintln!("{TAG} Stream decode failed: {e}");
                }
            });
        if let Err(e) = spawned {
            crate::verr!("{TAG} cannot spawn the decoder thread: {e}");
            self.end_track_on_refused_decoder(seek_to);
            return false;
        }

        // The start waits on its cushion: fetch at the boosted rate, like a far seek.
        self.governor.buffer_progress().request_seek_boost();
        // Installed once the stream exists; its events are only read by the poll, on this thread.
        self.exclusive.cancel = Some(cancel);
        self.exclusive.seek_tx = Some(seek_tx);
        self.exclusive.stream_id = Some(stream_id);
        self.current_buffer = Some(buffer);
        self.has_track = true;
        self.is_playing = !start_paused;
        // Playback starting ends the queued-seek window; `take_start_position` callers have
        // emptied it already. This retires the device-switch spawn path, where a seek left
        // armed would surface at the next pause and drag playback back to a stale position.
        self.user_seek_override = None;
        true
    }

    pub(in crate::player::thread) fn poll_exclusive_events(&mut self) {
        const VIA: Bypass = Bypass::Exclusive;
        if !self.is_exclusive_mode {
            return;
        }
        // Settled after the loop: the settle drops what the arms below still read.
        let mut decode_failure: Option<(String, PacketFailure)> = None;
        // Read before the drain and acted on after it: a typed exit speaks for itself first.
        let backend_died = self.exclusive_handle.as_ref().is_some_and(|h| h.is_dead());
        let events = self.exclusive_handle.as_ref().map(|h| h.poll_events());
        for ev in events.unwrap_or_default() {
            match ev {
                ExclusiveEvent::SeekSettled {
                    stream_id,
                    gen_id,
                    position,
                    refused,
                } => {
                    self.on_seek_settled(VIA, stream_id, gen_id, position, refused);
                }
                ExclusiveEvent::TimeUpdate { stream_id, secs } => {
                    self.on_time_update(VIA, stream_id, secs);
                }
                ExclusiveEvent::DecodeFailed {
                    stream_id,
                    error,
                    cause,
                } => {
                    if self.is_live_decoder(VIA, stream_id) {
                        crate::vprintln!("{TAG} decoder died: {error}");
                        decode_failure = Some((error, cause));
                    }
                }
                ExclusiveEvent::StartupFailed {
                    stream_id,
                    error,
                    cause,
                } => {
                    if self.is_live_decoder(VIA, stream_id) {
                        crate::vprintln!("{TAG} decoder never started: {error}");
                        decode_failure = Some((error, cause));
                    }
                }
                ExclusiveEvent::StateChange {
                    opened_under,
                    state,
                } => self.on_state_change(opened_under, state),
                ExclusiveEvent::Completed(stream_id) => {
                    self.on_completed(VIA, stream_id);
                }
                ExclusiveEvent::Duration { stream_id, secs } => {
                    self.on_duration(VIA, stream_id, secs);
                }
                // No shared replay: it would open the same gone device and report it a
                // second time. Answered as a device gone at open, which settles the load.
                ExclusiveEvent::DeviceNotFound(e) => {
                    crate::vprintln!("{TAG} Device not found: {e}");
                    if !self.leave_open_to_the_play() {
                        self.end_stream_on_lost_endpoint(self.gone_at_open());
                    }
                }
                ExclusiveEvent::ModeDisabled(e) => {
                    crate::vprintln!(
                        "{TAG} Exclusive mode disabled, falling back to shared mode: {e}"
                    );
                    self.fall_back(VIA, DeviceErrorKind::ExclusiveModeNotAllowed);
                }
                ExclusiveEvent::InitFailed(e) => {
                    crate::vprintln!("{TAG} Init failed, falling back to shared mode: {e}");
                    self.fall_back(VIA, DeviceErrorKind::ExclusiveInitFailed);
                }
                ExclusiveEvent::DeviceLocked(e) => {
                    crate::vprintln!("{TAG} Device locked by another process: {e}");
                    if !self.leave_open_to_the_play() {
                        self.fall_back(VIA, DeviceErrorKind::Locked);
                    }
                }
                ExclusiveEvent::FormatUnsupported { stream_id } => {
                    crate::vprintln!("{TAG} Format refused for stream {stream_id}");
                    // A device plugged back a moment ago refuses every format.
                    if self.leave_open_to_the_play() {
                        continue;
                    }
                    // Per-track skip: remember this track; its shared re-arm must not
                    // loop back into exclusive, but keep exclusive on globally
                    // (ExclusiveFormatUnsupported is not in the frontend disable list).
                    // Only the stream still owned may be marked: the refusal took the
                    // render thread down whichever stream it judged; the re-arm below
                    // is owed either way, but the mark belongs to the refused track.
                    if verdict_names_current_stream(self.exclusive.stream_id, Some(stream_id)) {
                        crate::vprintln!(
                            "{TAG} device can't do this track's format in exclusive; this track plays shared (exclusive stays on for other rates)"
                        );
                        self.exclusive.skip_track = self.current_track_id.clone();
                    } else {
                        crate::vprintln!(
                            "{TAG} format refused for superseded stream {stream_id} (current {:?}); re-arming shared without marking the live track",
                            self.exclusive.stream_id
                        );
                    }
                    self.fall_back(VIA, DeviceErrorKind::ExclusiveFormatUnsupported);
                }
                ExclusiveEvent::EndpointFailed(failure) => match failure {
                    // The device went while the stream played: paused and reported once.
                    // No shared replay: it would open the same gone device.
                    EndpointFailure::Lost(loss) => {
                        crate::vprintln!(
                            "{TAG} exclusive endpoint lost ({loss}): paused, no shared replay"
                        );
                        self.end_stream_on_lost_endpoint(LostEndpoint::LostInPlay);
                    }
                    EndpointFailure::GoneAtOpen(e) => {
                        crate::vprintln!("{TAG} exclusive endpoint gone at open: {e}");
                        if !self.leave_open_to_the_play() {
                            self.end_stream_on_lost_endpoint(self.gone_at_open());
                        }
                    }
                    EndpointFailure::Broken(e) => {
                        crate::verr!("{TAG} endpoint failed, re-arming shared: {e}");
                        self.fall_back(VIA, DeviceErrorKind::Unknown);
                    }
                },
            }
        }

        // A device that failed in the same poll has handed the track to shared, paused it or ended
        // it: this verdict is dropped, and any later decoder judges the bytes again.
        if let Some((error, cause)) = decode_failure
            && self.is_exclusive_mode
        {
            self.settle_bypass_decode_failure(error, cause);
        }

        // The render thread stopped without saying so. Reaching here means a panic,
        // because every typed exit reports before returning: no error value, and no
        // hook turns one into anything. Judged on `is_finished`, a FACT not a deadline:
        // there is no healthy state it can misread, which is why polling it is safe
        // where a timer would not be.
        if backend_died && self.is_exclusive_mode && self.exclusive_handle.is_some() {
            crate::verr!("{TAG} render thread died; re-arming shared");
            self.fall_back(VIA, DeviceErrorKind::ExclusiveBackendDied);
        }

        if self.is_exclusive_mode {
            self.release_when_idle(VIA, self.exclusive.stream_id.is_some());
        } else {
            self.exclusive_handle = None;
        }
    }

    /// Nobody asked for sound: a device that would not open is not spoken of, as in shared, and the
    /// next Play asks it again. `false`: a track plays, or a load still awaits its length.
    fn leave_open_to_the_play(&mut self) -> bool {
        if self.is_playing || self.awaits_length() {
            return false;
        }
        self.release_paused_track(Bypass::Exclusive);
        self.exclusive_handle = None;
        crate::vprintln!("{TAG} nothing plays: the next Play opens the device again");
        true
    }

    /// The device went before the stream opened. A load ends there, on the shared open's NotFound;
    /// a track that a Play brought back waits in its place, as after a loss.
    fn gone_at_open(&self) -> LostEndpoint {
        if self.has_track && self.duration_announced {
            LostEndpoint::LostInPlay
        } else {
            LostEndpoint::GoneAtOpen
        }
    }

    /// The endpoint ended the stream and the render is gone. The page hears why after the pause
    /// the render owed it; the rest is settled once the mode is cleared.
    fn end_stream_on_lost_endpoint(&mut self, lost: LostEndpoint) {
        self.retire_bypass_reader(Bypass::Exclusive);
        // True while a load's stream never opened: only the render's Duration, sent at
        // adoption, clears it, and until then load() still awaits a length.
        let owes_length = !self.duration_announced;
        if self.is_playing {
            if !owes_length {
                if !self.backend_live {
                    self.announce_untaken_play();
                }
                (self.callback)(PlayerEvent::StateChange(
                    PlaybackState::Paused,
                    self.current_seq,
                ));
            }
            self.pause_transport(false);
        }
        // Before the mode clears: the default reopen reads it.
        match lost {
            LostEndpoint::GoneAtOpen => self.report_gone_at_open(),
            LostEndpoint::LostInPlay => self.handle_device_lost(),
        }
        self.is_exclusive_mode = false;
        self.settle_seek_on_release();
        let replaced = self.replaced_by_a_load();
        let (had_track, _) = self.release_failed_track(Bypass::Exclusive);
        if owes_length && had_track && !replaced {
            self.end_failed_track(
                "the exclusive output was lost before the stream opened".into(),
                MediaErrorCode::UnreadableFile,
                Some(lost.kind()),
            );
        } else {
            // Left set, a same-track reload is skipped as idempotent with nothing to resume.
            self.set_committed_track(None);
        }
    }

    /// Before a device list leaves, ends exclusive if its card was unplugged: TIDAL hears of the
    /// loss first. The engine would report it a moment later, and never while paused.
    /// `true`: exclusive was left just now.
    #[cfg(target_os = "linux")]
    pub(in crate::player::thread) fn lose_unplugged_card(&mut self) -> bool {
        let engaged = self.is_exclusive_mode;
        // The engine may have reported the loss already.
        self.poll_exclusive_events();
        if self.is_exclusive_mode && crate::player::alsa::unplugged() {
            crate::vprintln!("{TAG} the card was unplugged");
            self.end_stream_on_lost_endpoint(if self.awaits_length() {
                LostEndpoint::GoneAtOpen
            } else {
                LostEndpoint::LostInPlay
            });
            self.exclusive_handle = None;
        }
        engaged && !self.is_exclusive_mode
    }

    /// A device gone at open is reported as the shared open reports it: NotFound once. Unlike
    /// a loss in play it lists no devices and arms no default reopen.
    fn report_gone_at_open(&self) {
        (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::NotFound));
    }
}

/// How the exclusive endpoint went, which decides what the page hears.
#[derive(Clone, Copy)]
enum LostEndpoint {
    /// Before the stream opened: NotFound once, as the shared open reports it.
    GoneAtOpen,
    /// While the stream played: a device loss that drops the track and arms no default reopen.
    /// A Play brings it back: from the bytes in memory, or else from its retained source.
    LostInPlay,
}

impl LostEndpoint {
    fn kind(self) -> DeviceErrorKind {
        match self {
            Self::GoneAtOpen => DeviceErrorKind::NotFound,
            Self::LostInPlay => DeviceErrorKind::Disconnected,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass/exclusive.rs"]
mod tests;
