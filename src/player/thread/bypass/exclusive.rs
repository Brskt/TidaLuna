use super::{seek_ack_is_current, verdict_names_current_stream};
use crate::player::packet_failure::PacketFailure;
use crate::player::thread::PlayerThread;
#[cfg(target_os = "windows")]
use crate::player::thread::device::{Held, SwitchRearm};
use crate::player::thread::playback::{relays_backend_state, stream_state_seq};
use crate::player::wasapi::{EndpointFailure, ExclusiveEvent};
use crate::player::{
    DeviceErrorKind, EXCLUSIVE_STREAM_SEQ, MediaErrorCode, PlaybackState, PlayerEvent, wasapi,
};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::thread;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// A fresh `stream_id` makes the render drop the prior decoder's stale PushPcm. No `Stop`
    /// (it emits `Stopped`, which clears the host-side track); the new `StartStream` is the
    /// reset. `false`: the track is already ended (no handle, or the OS refused the thread).
    #[cfg(target_os = "windows")]
    pub(in crate::player::thread) fn spawn_exclusive_decoder(
        &mut self,
        buffer: crate::player::buffer::RamBuffer,
        seek_to: Option<f64>,
        start_paused: bool,
    ) -> bool {
        let Some(cmd_tx) = self.exclusive_handle.as_ref().map(|h| h.command_sender()) else {
            self.end_track_on_refused_decoder(seek_to);
            return false;
        };
        // Wake the retired reader to see the cancel and quiesce instead
        // of parking up to the read timeout while the new stream contends for
        // the same buffer (matches handle_set_audio_device).
        super::super::retire_reader(
            &mut self.exclusive_stream_cancel,
            self.current_buffer.as_ref(),
        );
        // Holds the opening position until the stream reports one: a refused open reports none,
        // and the shared replay or the next Play reads it.
        self.last_exclusive_pos = Some(seek_to.unwrap_or(0.0));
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
                if let Err(e) = wasapi::stream_flac_reader_to_wasapi(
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
                    crate::vprintln!("[WASAPI] Stream decode failed: {e}");
                }
            });
        if let Err(e) = spawned {
            crate::verr!("[WASAPI] cannot spawn the decoder thread: {e}");
            self.end_track_on_refused_decoder(seek_to);
            return false;
        }

        // The start waits on its cushion: fetch at the boosted rate, like a far seek.
        self.governor.buffer_progress().request_seek_boost();
        // Installed once the stream exists; its events are only read by the poll, on this thread.
        self.exclusive_stream_cancel = Some(cancel);
        self.exclusive_seek_tx = Some(seek_tx);
        // Record the live stream_id to keep Play/Pause stream-scoped: a premature
        // or stale command must not act on a superseded render context (mirrors
        // current_asio_stream_id).
        self.current_exclusive_stream_id = Some(stream_id);
        self.current_buffer = Some(buffer);
        self.has_track = true;
        self.is_playing = !start_paused;
        // Playback starting ends the queued-seek window; `take_start_position` callers have
        // emptied it already. This retires the device-switch spawn path, where a seek left
        // armed would surface at the next pause and drag playback back to a stale position.
        self.user_seek_override = None;
        true
    }

    #[cfg(target_os = "windows")]
    pub(in crate::player::thread) fn start_exclusive_playback(
        &mut self,
        buffer: crate::player::buffer::RamBuffer,
        start_paused: bool,
    ) -> super::BypassStart {
        if !self.is_exclusive_mode {
            return super::BypassStart::NotEngaged;
        }
        // The new StartStream re-bases the render in place (no teardown that would
        // null the just-loaded track on a playlist-advance). A queued user seek wins
        // over the load-time resume position.
        let seek_to = self.take_start_position();
        if self.spawn_exclusive_decoder(buffer, seek_to, start_paused) {
            super::BypassStart::Started
        } else {
            super::BypassStart::Refused
        }
    }

    #[cfg(target_os = "windows")]
    pub(in crate::player::thread) fn poll_exclusive_events(&mut self) {
        if self.is_exclusive_mode {
            // Settled after the loop, outside the handle borrow: the settle takes `&mut
            // self`, where the arms below only touch fields.
            let mut decode_failure: Option<(String, PacketFailure)> = None;
            // Read before the drain and acted on after it, for the same borrow reason.
            let backend_died = self.exclusive_handle.as_ref().is_some_and(|h| h.is_dead());
            if let Some(ref handle) = self.exclusive_handle {
                for ev in handle.poll_events() {
                    match ev {
                        ExclusiveEvent::SeekSettled {
                            stream_id,
                            gen_id,
                            position,
                            refused,
                        } => {
                            // Both halves of the identity are needed: the stream rejects an ack
                            // from a replaced decoder, the generation rejects an older sibling
                            // seek's ack on that same decoder.
                            if seek_ack_is_current(
                                self.current_exclusive_stream_id,
                                self.seek_ack_gen,
                                stream_id,
                                gen_id,
                            ) {
                                self.clear_seek_pin();
                                if let Some(track_id) = self.current_track_id.clone() {
                                    // Clear first, accepted or refused: `set` drops anything at
                                    // or under RESUME_MIN_SECONDS, which leaves an older and
                                    // later entry standing.
                                    self.resume_store.clear(&track_id);
                                    self.resume_store.set(&track_id, position);
                                    self.resume_store.flush_if_due(refused);
                                }
                                self.last_exclusive_pos = Some(position);
                                // handle_seek announced Seeking; its end is owed. A reader parked
                                // again is told by the next poll.
                                self.buffer_stalled = false;
                                (self.callback)(PlayerEvent::StateChange(
                                    self.settled_state(),
                                    self.current_seq,
                                ));
                                (self.callback)(PlayerEvent::TimeUpdate(
                                    position,
                                    self.current_seq,
                                ));
                            }
                        }
                        ExclusiveEvent::TimeUpdate { stream_id, secs: t } => {
                            // The replaced stream plays on until this one opens.
                            if !verdict_names_current_stream(
                                self.current_exclusive_stream_id,
                                stream_id,
                            ) {
                                continue;
                            }
                            // While a seek is pending the render still reports the pre-seek
                            // position (not rebased until the flush lands); pin the UI to the
                            // target. Only SeekSettled ends the pin: distance from the target
                            // cannot tell a refused seek from a stale report, which is what
                            // left the pin held for the rest of the track.
                            let report = match self.seek_target {
                                Some(target) if self.seeking => target,
                                _ => t,
                            };
                            // Only a settled seek writes a seek position: the pin is a target no
                            // backend has accepted, and a pause arriving mid-seek forces a flush
                            // that would put it on disk.
                            if !self.seeking
                                && let Some(track_id) = self.current_track_id.as_ref()
                            {
                                self.resume_store.set(track_id, report);
                                self.resume_store.flush_if_due(false);
                            }
                            // Floor-free live position for an exclusive->shared re-arm.
                            self.last_exclusive_pos = Some(report);
                            (self.callback)(PlayerEvent::TimeUpdate(report, self.current_seq));
                        }
                        ExclusiveEvent::DecodeFailed {
                            stream_id,
                            error,
                            cause,
                        } => {
                            if self.current_exclusive_stream_id == Some(stream_id) {
                                crate::vprintln!("[WASAPI] decoder died: {error}");
                                decode_failure = Some((error, cause));
                            }
                        }
                        // The id is the only scope this one gets: the render could not supply
                        // one, never having adopted the stream. The cause travels with it,
                        // classified at the probe: that read goes through the streaming buffer,
                        // which is the network path; a stall at track start is the same
                        // `TimedOut` a stall mid-track raises.
                        ExclusiveEvent::StartupFailed {
                            stream_id,
                            error,
                            cause,
                        } => {
                            if self.current_exclusive_stream_id == Some(stream_id) {
                                crate::vprintln!("[WASAPI] decoder never started: {error}");
                                decode_failure = Some((error, cause));
                            }
                        }
                        ExclusiveEvent::StateChange {
                            opened_under,
                            state,
                        } => {
                            // An earlier load's stream says nothing of this one's device.
                            if opened_under == self.load_seq {
                                self.backend_live = state == PlaybackState::Active;
                            }
                            // The page now reads Active: a reader still parked is told again.
                            if state == PlaybackState::Active {
                                self.buffer_stalled = false;
                            }
                            // Relayed whichever stream it describes: the retired stream's
                            // pause is the plugins' only NOT_PLAYING in this mode. Only the seq
                            // names the stream; the load that replaced it never hears it.
                            if relays_backend_state(
                                state,
                                opened_under,
                                self.load_seq,
                                self.idle_state,
                                self.is_playing,
                            ) {
                                (self.callback)(PlayerEvent::StateChange(
                                    state,
                                    stream_state_seq(opened_under, self.load_seq, self.current_seq),
                                ));
                            }
                        }
                        ExclusiveEvent::Completed(sid) => {
                            // Ignore a completion from a superseded stream (a newer track
                            // already loaded): only the current stream's completion clears
                            // the track; a stale one would force a spurious re-arm/double-load.
                            if self.current_exclusive_stream_id == Some(sid) {
                                if let Some(track_id) = self.current_track_id.as_ref() {
                                    self.resume_store.clear(track_id);
                                    self.resume_store.flush_if_due(true);
                                }
                                self.has_track = false;
                                self.is_playing = false;
                                // A seek in flight when the track ended can no longer be
                                // answered: its sender dies below, and the pin would hold the
                                // command loop at its 1ms seeking cadence until the next load.
                                self.clear_seek_pin();
                                self.store_finished_ciphertext();
                                self.release_finished_buffer();
                                self.current_track_id = None;
                                self.set_committed_track(None);
                                self.last_exclusive_pos = None;
                                // Decoder exited (EndStream), its seek receiver
                                // dropped: clear the dead sender; a later
                                // seek/play respawns a decoder.
                                self.exclusive_seek_tx = None;
                                self.governor.buffer_progress().set_playback_active(false);
                                (self.callback)(PlayerEvent::StateChange(
                                    PlaybackState::Completed,
                                    self.current_seq,
                                ));
                            } else {
                                // Logged, unlike the ASIO twin's silent drop: its own
                                // `FormatUnsupported`/`RateUnsupported` siblings name the
                                // superseded stream, and a completion earns the same.
                                crate::vprintln!(
                                    "[WASAPI] completion for superseded stream {}; current is {:?}",
                                    sid,
                                    self.current_exclusive_stream_id
                                );
                            }
                        }
                        ExclusiveEvent::Duration { stream_id, secs } => {
                            // Forwarded only for the stream still owned, which is what makes
                            // the id below the right one: it names the track this thread is
                            // committed to, and a superseded stream measured another.
                            if verdict_names_current_stream(
                                self.current_exclusive_stream_id,
                                Some(stream_id),
                            ) {
                                self.current_duration = secs;
                                (self.callback)(PlayerEvent::Duration(
                                    secs,
                                    self.current_seq,
                                    self.current_product_id.clone(),
                                ));
                                self.duration_announced = true;
                            }
                        }
                        // No shared replay: it would open the same gone device and report it a
                        // second time. Answered as a device gone at open, which settles the load.
                        ExclusiveEvent::DeviceNotFound(e) => {
                            crate::vprintln!("[WASAPI] Device not found: {e}");
                            self.end_stream_on_lost_endpoint(LostEndpoint::GoneAtOpen);
                        }
                        ExclusiveEvent::ModeDisabled(e) => {
                            crate::vprintln!(
                                "[WASAPI] Exclusive mode disabled, falling back to shared mode: {e}"
                            );
                            self.fall_back_from_exclusive(DeviceErrorKind::ExclusiveModeNotAllowed);
                        }
                        ExclusiveEvent::InitFailed(e) => {
                            crate::vprintln!(
                                "[WASAPI] Init failed, falling back to shared mode: {e}"
                            );
                            self.fall_back_from_exclusive(DeviceErrorKind::ExclusiveInitFailed);
                        }
                        ExclusiveEvent::DeviceLocked(e) => {
                            crate::vprintln!("[WASAPI] Device locked by another process: {e}");
                            self.fall_back_from_exclusive(DeviceErrorKind::Locked);
                        }
                        ExclusiveEvent::FormatUnsupported { stream_id } => {
                            // Per-track skip: remember this track; its shared re-arm must not
                            // loop back into exclusive, but keep exclusive on globally
                            // (ExclusiveFormatUnsupported is not in the frontend disable list).
                            // Only the stream still owned may be marked: the refusal took the
                            // render thread down whichever stream it judged; the re-arm below
                            // is owed either way, but the mark belongs to the refused track.
                            if verdict_names_current_stream(
                                self.current_exclusive_stream_id,
                                Some(stream_id),
                            ) {
                                crate::vprintln!(
                                    "[WASAPI] device can't do this track's format in exclusive; this track plays shared (exclusive stays on for other rates)"
                                );
                                self.exclusive_skip_track = self.current_track_id.clone();
                            } else {
                                crate::vprintln!(
                                    "[WASAPI] format refused for superseded stream {stream_id} (current {:?}); re-arming shared without marking the live track",
                                    self.current_exclusive_stream_id
                                );
                            }
                            self.fall_back_from_exclusive(
                                DeviceErrorKind::ExclusiveFormatUnsupported,
                            );
                        }
                        ExclusiveEvent::EndpointFailed(failure) => match failure {
                            // The device went while the stream played: paused and reported once.
                            // No shared replay: it would open the same gone device.
                            EndpointFailure::Lost(loss) => {
                                crate::vprintln!(
                                    "[WASAPI] exclusive endpoint lost ({loss:?}): paused, no shared replay"
                                );
                                self.end_stream_on_lost_endpoint(LostEndpoint::LostInPlay);
                            }
                            // Gone before the stream opened: the shared open's NotFound, which
                            // ends the track and stays terminal for the page.
                            EndpointFailure::GoneAtOpen(e) => {
                                crate::vprintln!("[WASAPI] exclusive endpoint gone at open: {e}");
                                self.end_stream_on_lost_endpoint(LostEndpoint::GoneAtOpen);
                            }
                            EndpointFailure::Broken(e) => {
                                crate::verr!("[WASAPI] endpoint failed, re-arming shared: {e}");
                                self.fall_back_from_exclusive(DeviceErrorKind::Unknown);
                            }
                        },
                    }
                }
            }

            if let Some((error, cause)) = decode_failure {
                self.settle_bypass_decode_failure(error, cause);
            }

            // The render thread stopped without saying so. Reaching here means a panic,
            // because every typed exit reports before returning: no error value, and no
            // hook turns one into anything. Judged on `is_finished`, a FACT not a deadline:
            // there is no healthy state it can misread, which is why polling it is safe
            // where a timer would not be.
            if backend_died && self.is_exclusive_mode {
                crate::verr!("[WASAPI] render thread died; re-arming shared");
                self.fall_back_from_exclusive(DeviceErrorKind::ExclusiveBackendDied);
            }

            if !self.is_exclusive_mode {
                self.exclusive_handle = None;
            }

            // Armed by the state, whatever led there: a pause, a paused open, a track's end.
            if !self.is_playing
                && self.loading_gen.is_none()
                && !self.awaits_length()
                && self.current_exclusive_stream_id.is_some()
                && self.exclusive_release_at.is_none()
            {
                self.exclusive_release_at =
                    Some(std::time::Instant::now() + super::super::EXCLUSIVE_PAUSE_RELEASE);
            }

            // Debounced release: once nothing has played for EXCLUSIVE_PAUSE_RELEASE, hand the
            // device back to other apps. has_track=false + committed cleared makes the next play
            // re-arm (decide_play ReArm) or a same-track reload reopen (no idempotent
            // skip); both reopen the client. `loading_gen` blocks an in-flight load, LoadStarted
            // landing well before handle_load clears the timer. Re-read each tick rather than
            // cleared at that transition, a hand-cleared deadline being the omission that opened
            // this window; `LoadSettleGuard` drops on every load exit, so the term cannot stick.
            if self.is_exclusive_mode
                && !self.is_playing
                && self.loading_gen.is_none()
                && let Some(at) = self.exclusive_release_at
                && std::time::Instant::now() >= at
            {
                self.exclusive_release_at = None;
                self.free_backend_now();
                self.settle_seek_on_release();
                self.has_track = false;
                self.set_committed_track(None);
                crate::vprintln!(
                    "[WASAPI] Released the idle exclusive device (other apps can use it)"
                );
            }
        }
    }

    /// Leaves exclusive for shared output after `kind`, which the page hears first. The reader
    /// is retired: its decoder throttles against a render that no longer consumes.
    #[cfg(target_os = "windows")]
    fn fall_back_from_exclusive(&mut self, kind: DeviceErrorKind) {
        super::super::retire_reader(
            &mut self.exclusive_stream_cancel,
            self.current_buffer.as_ref(),
        );
        self.is_exclusive_mode = false;
        (self.callback)(PlayerEvent::DeviceError(kind));
        self.rearm_shared_after_exclusive_failure(kind);
    }

    /// Exclusive WASAPI failed (OS denied exclusive, or the device is locked): bring the track
    /// back in shared at the live position, on the held bytes where they serve and by a fresh
    /// load otherwise. Mirrors `rearm_shared_after_asio_failure`. No-op without a track.
    /// `kind` is the failure just reported, which ends a track nothing can re-arm.
    #[cfg(target_os = "windows")]
    pub(super) fn rearm_shared_after_exclusive_failure(&mut self, kind: DeviceErrorKind) {
        // An ended track is not played again. Asked before the reset below, which makes a
        // live one read the same.
        if matches!(self.held(), Held::Gone) {
            return;
        }
        // Held bytes come back as a switch to shared brings them, network or not.
        if self.duration_announced && matches!(self.switch_rearm(None), SwitchRearm::Reuse(_)) {
            self.current_exclusive_stream_id = None;
            self.exclusive_seek_tx = None;
            self.loading_gen = None;
            self.pending_play = None;
            let device = self.current_device_id.clone();
            self.exclusive_to_shared(device.unwrap_or_else(|| "default".into()));
            return;
        }
        let (had_track, was_playing) = self.release_failed_exclusive_track();

        // Prefer the live exclusive position (floor-free); fall back to resume_store.
        let retained = super::super::retained_track();
        let position =
            self.resume_position(self.last_exclusive_pos, retained.as_ref().map(|r| &r.track));
        self.last_exclusive_pos = None;
        if let Some(retained) = retained {
            (self.callback)(PlayerEvent::ReplayRequest {
                track: retained.track,
                expected_gen: retained.load_gen,
                position,
                play: was_playing,
            });
        } else {
            crate::vprintln!(
                "[WASAPI] exclusive fallback: non-replayable source, playback stopped (cannot re-arm shared)"
            );
            if had_track {
                self.end_failed_track(
                    "exclusive output failed on a track shared output cannot re-arm".into(),
                    MediaErrorCode::UnreadableFile,
                    Some(kind),
                );
            }
        }
    }

    /// Drops the transport state of a refused exclusive stream; returns whether a track was
    /// held and whether it was playing.
    fn release_failed_exclusive_track(&mut self) -> (bool, bool) {
        let had_track = self.has_track;
        let was_playing = self.is_playing;
        self.has_track = false;
        self.is_playing = false;
        self.loading_gen = None;
        self.pending_play = None;
        self.seeking = false;
        self.seek_target = None;
        self.exclusive_seek_tx = None;
        // No render thread is left behind a refusal to own this stream. The panic gate keys on
        // the mode, which each refusal arm clears before the gate runs, not on this id. The
        // ASIO twin keeps its id: no ASIO refusal ends its control thread.
        self.current_exclusive_stream_id = None;
        (had_track, was_playing)
    }

    /// The endpoint ended the stream and the render is gone. The page hears why after the pause
    /// the render owed it; the rest is settled once the mode is cleared.
    fn end_stream_on_lost_endpoint(&mut self, lost: LostEndpoint) {
        super::super::retire_reader(
            &mut self.exclusive_stream_cancel,
            self.current_buffer.as_ref(),
        );
        // True while a load's stream never opened: only the render's Duration, sent at
        // adoption, clears it, and until then load() still awaits a length.
        let owes_length = !self.duration_announced;
        if self.is_playing && !owes_length {
            (self.callback)(PlayerEvent::StateChange(
                PlaybackState::Paused,
                self.current_seq,
            ));
        }
        // Before the mode clears: the pause bookkeeping and the default reopen read it.
        match lost {
            LostEndpoint::GoneAtOpen => self.report_gone_at_open(),
            LostEndpoint::LostInPlay => self.handle_device_lost(),
        }
        self.is_exclusive_mode = false;
        self.settle_seek_on_release();
        let (had_track, _) = self.release_failed_exclusive_track();
        if owes_length && had_track {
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

    /// A device gone at open is reported as the shared open reports it: NotFound once. Unlike
    /// a loss in play it lists no devices and arms no default reopen.
    fn report_gone_at_open(&mut self) {
        if self.is_playing {
            self.handle_pause();
        }
        (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::NotFound));
    }
}

/// How the exclusive endpoint went, which decides what the page hears.
#[derive(Clone, Copy)]
enum LostEndpoint {
    /// Before the stream opened: NotFound once, as the shared open reports it.
    GoneAtOpen,
    /// While the stream played: a device loss that drops the track and arms no default reopen.
    /// A Play reloads it from its retained source; a DASH track has none.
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
