use super::{Bypass, seek_ack_is_current, verdict_names_current_stream};
use crate::player::thread::PlayerThread;
use crate::player::thread::device::{Held, SwitchRearm};
use crate::player::thread::playback::{relays_backend_state, stream_state_seq};
use crate::player::{DeviceErrorKind, MediaErrorCode, PlaybackState, PlayerEvent};
use std::time::Instant;

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// `true` when the ack answers the awaited seek. Both halves of its identity are needed: the
    /// stream rejects an ack from a replaced decoder, the generation one from an older sibling
    /// seek on that same decoder.
    pub(super) fn on_seek_settled(
        &mut self,
        via: Bypass,
        stream_id: u32,
        gen_id: u32,
        position: f64,
        refused: bool,
    ) -> bool {
        if !seek_ack_is_current(
            self.slot(via).stream_id,
            self.seek_ack_gen,
            stream_id,
            gen_id,
        ) {
            return false;
        }
        self.clear_seek_pin();
        if let Some(track_id) = self.current_track_id.clone() {
            // Clear first, accepted or refused: `set` drops anything at or under
            // RESUME_MIN_SECONDS, which leaves an older and later entry standing.
            self.resume_store.clear(&track_id);
            self.resume_store.set(&track_id, position);
            self.resume_store.flush_if_due(refused);
        }
        let slot = self.slot_mut(via);
        slot.opening_at = None;
        slot.last_pos = Some(position);
        // `seek_bypass` announced Seeking; its end is owed. A reader parked again is told by the
        // next poll.
        self.buffer_stalled = false;
        (self.callback)(PlayerEvent::StateChange(
            self.settled_state(),
            self.current_seq,
        ));
        (self.callback)(PlayerEvent::TimeUpdate(position, self.current_seq));
        true
    }

    /// The position told to the page. `None`: the report is not the live stream's. A replaced one
    /// plays on until the new one opens.
    pub(super) fn on_time_update(
        &mut self,
        via: Bypass,
        stream_id: Option<u32>,
        secs: f64,
    ) -> Option<f64> {
        let slot = self.slot(via);
        if !verdict_names_current_stream(slot.stream_id, stream_id) {
            return None;
        }
        let opening_at = slot.opening_at;
        // While a seek is pending the backend still reports the pre-seek position; pin the UI to
        // the target. Only SeekSettled ends the pin: distance from the target cannot tell a
        // refused seek from a stale report.
        let report = match self.seek_target {
            Some(target) if self.seeking => target,
            _ => opening_at.unwrap_or(secs),
        };
        // Only a settled seek writes a seek position: the pin is a target no backend has
        // accepted, and a pause arriving mid-seek forces a flush that would put it on disk.
        if !self.seeking
            && opening_at.is_none()
            && let Some(track_id) = self.current_track_id.as_ref()
        {
            self.resume_store.set(track_id, report);
            self.resume_store.flush_if_due(false);
        }
        self.slot_mut(via).last_pos = Some(report);
        (self.callback)(PlayerEvent::TimeUpdate(report, self.current_seq));
        Some(report)
    }

    /// Relayed whichever stream it describes: the retired stream's pause is the plugins' only
    /// NOT_PLAYING in these modes. Only the seq names the stream; the load that replaced it never
    /// hears it.
    pub(super) fn on_state_change(&mut self, opened_under: u32, state: PlaybackState) {
        // An earlier load's stream says nothing of this one's device.
        if opened_under == self.load_seq {
            self.backend_live = state == PlaybackState::Active;
        }
        // The page now reads Active: a reader still parked is told again.
        if state == PlaybackState::Active {
            self.buffer_stalled = false;
        }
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

    /// `false` for a superseded stream (a newer track already loaded): clearing the track on it
    /// would force a spurious re-arm/double-load.
    pub(super) fn on_completed(&mut self, via: Bypass, stream_id: u32) -> bool {
        let current = self.slot(via).stream_id;
        if current != Some(stream_id) {
            crate::vprintln!(
                "{} completion for superseded stream {stream_id}; current is {current:?}",
                via.tag()
            );
            return false;
        }
        if let Some(track_id) = self.current_track_id.as_ref() {
            self.resume_store.clear(track_id);
            self.resume_store.flush_if_due(true);
        }
        self.has_track = false;
        self.is_playing = false;
        // A seek in flight when the track ended can no longer be answered: its sender dies below,
        // and the pin would hold the command loop at its 1ms seeking cadence until the next load.
        self.clear_seek_pin();
        self.store_finished_ciphertext();
        self.release_finished_buffer();
        self.current_track_id = None;
        self.set_committed_track(None);
        let slot = self.slot_mut(via);
        slot.last_pos = None;
        // The decoder parks at EOF on this channel: dropping the sender ends it.
        slot.seek_tx = None;
        self.governor.buffer_progress().set_playback_active(false);
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Completed,
            self.current_seq,
        ));
        true
    }

    /// Forwarded only for the stream still owned, which is what makes the product id the right
    /// one: it names the track this thread is committed to, and a superseded stream measured
    /// another.
    pub(super) fn on_duration(&mut self, via: Bypass, stream_id: u32, secs: f64) {
        if !verdict_names_current_stream(self.slot(via).stream_id, Some(stream_id)) {
            return;
        }
        self.announce_length(secs);
    }

    pub(in crate::player::thread) fn announce_length(&mut self, secs: f64) {
        self.current_duration = secs;
        self.duration_announced = true;
        let event = if self.replaced_by_a_load() {
            PlayerEvent::HeldDuration
        } else {
            PlayerEvent::Duration
        };
        (self.callback)(event(
            secs,
            self.current_seq,
            self.current_product_id.clone(),
        ));
    }

    /// The stream id is the only scope of a startup failure report: a backend relays one whatever
    /// stream it holds.
    pub(super) fn is_live_decoder(&self, via: Bypass, stream_id: u32) -> bool {
        self.slot(via).stream_id == Some(stream_id)
    }

    /// Debounced release: once nothing has played for `BYPASS_IDLE_RELEASE`, the device goes back
    /// to other apps. `held`: there is one to hand back. Armed by the state, whatever led there:
    /// a pause, a paused open, a track's end.
    pub(super) fn release_when_idle(&mut self, via: Bypass, held: bool) {
        // `loading_gen`: no release mid-load, LoadStarted landing well before handle_load
        // clears the timer. Re-read each tick, never cleared by hand at that transition.
        // `LoadSettleGuard` drops on every load exit: the term cannot stick.
        if self.is_playing || self.loading_gen.is_some() {
            return;
        }
        let Some(at) = self.slot(via).release_at else {
            if held && !self.awaits_length() {
                self.arm_bypass_release(via);
            }
            return;
        };
        if Instant::now() < at {
            return;
        }
        self.release_paused_track(via);
        crate::vprintln!(
            "{} Released the idle device (other apps can use it)",
            via.tag()
        );
    }

    /// The device goes back, the bytes and the position stay for the next Play.
    pub(super) fn release_paused_track(&mut self, via: Bypass) {
        self.slot_mut(via).release_at = None;
        self.free_backend_now();
        self.settle_seek_on_release();
        // Both cleared: the next Play takes the released bytes or re-arms, and a same-track reload
        // reopens instead of being skipped as idempotent.
        self.has_track = false;
        self.set_committed_track(None);
    }

    /// Leaves a bypass output for shared after `error`, which the page hears first. The reader is
    /// retired: its decoder throttles against a backend that no longer consumes.
    pub(super) fn fall_back(&mut self, via: Bypass, error: DeviceErrorKind) {
        self.retire_bypass_reader(via);
        match via {
            Bypass::Exclusive => self.is_exclusive_mode = false,
            Bypass::Asio => self.is_asio_mode = false,
        }
        self.retake = matches!(
            error,
            DeviceErrorKind::ExclusiveFormatUnsupported | DeviceErrorKind::AsioRateUnsupported
        )
        .then_some(via);
        (self.callback)(PlayerEvent::DeviceError(error));
        self.rearm_shared(via, error);
    }

    /// Brings the track back in shared at the live position, on the held bytes where they serve
    /// and by a fresh load otherwise: the page never re-arms after a bypass failure. `error` is the
    /// failure just reported, which ends a track nothing can re-arm.
    pub(super) fn rearm_shared(&mut self, via: Bypass, error: DeviceErrorKind) {
        // An ended track is not played again. Asked before the reset below, which makes a live
        // one read the same.
        if matches!(self.held(), Held::Gone) {
            return;
        }
        // `None` until a page load's first report. That load seeks by itself later: start at 0.0,
        // not where the track was last left.
        self.slot_mut(via).last_pos.get_or_insert(0.0);
        // Held bytes come back as a switch to shared brings them, network or not.
        if matches!(self.switch_rearm(None), SwitchRearm::Reuse(_)) {
            match via {
                Bypass::Exclusive => self.exclusive.stream_id = None,
                // The switch leaves ASIO itself, once the driver has drained.
                Bypass::Asio => self.is_asio_mode = true,
            }
            self.clear_own_load();
            let device = self.current_device_id.clone();
            self.bypass_to_shared(via, device.unwrap_or_else(|| "default".into()));
            return;
        }
        // The newer load plays in shared by itself: loaded again, it would lose its own Play.
        let replaced = self.replaced_by_a_load();
        let (had_track, was_playing) = self.release_failed_track(via);
        if replaced {
            self.set_committed_track(None);
            return;
        }

        // Prefer the live position (floor-free); fall back to resume_store.
        let retained = super::super::retained_track();
        let live = self.slot_mut(via).last_pos.take();
        let position = self.resume_position(live, retained.as_ref().map(|r| &r.track));
        if let Some(retained) = retained {
            (self.callback)(PlayerEvent::ReplayRequest {
                expected_gen: self.replayed_gen(&retained, was_playing),
                track: retained.track,
                position,
                play: was_playing,
            });
            return;
        }
        // Non-replayable source (DASH): logged to keep the silent stop diagnosable.
        crate::vprintln!(
            "{} fallback: non-replayable source, playback stopped (cannot re-arm shared)",
            via.tag()
        );
        if had_track {
            let reason = match via {
                Bypass::Exclusive => {
                    "exclusive output failed on a track shared output cannot re-arm"
                }
                Bypass::Asio => "ASIO failed on a track shared output cannot re-arm",
            };
            self.end_failed_track(reason.into(), MediaErrorCode::UnreadableFile, Some(error));
        }
    }

    /// The load a replay of `retained` stands for. A stop since then took a newer generation, which
    /// only a Play after it may go past.
    pub(in crate::player::thread) fn replayed_gen(
        &self,
        retained: &crate::state::RetainedTrack,
        playing: bool,
    ) -> u32 {
        self.stopped_gen
            .filter(|_| playing)
            .unwrap_or(retained.load_gen)
    }

    /// A load newer than the held track is on its way: the page awaits its length, not this one's.
    pub(in crate::player::thread) fn replaced_by_a_load(&self) -> bool {
        self.loading_gen
            .is_some_and(|load| self.buffer_load_gen != Some(load))
    }

    /// Ends the wait for the held track's load and drops its deferred Play. Both stay when a newer
    /// load is on its way: they are that load's.
    pub(in crate::player::thread) fn clear_own_load(&mut self) {
        if !self.replaced_by_a_load() {
            self.loading_gen = None;
            self.pending_play = None;
        }
    }

    /// Drops the transport state of a refused stream; returns whether a track was held and
    /// whether it was playing.
    pub(super) fn release_failed_track(&mut self, via: Bypass) -> (bool, bool) {
        let had_track = self.has_track;
        let was_playing = self.is_playing;
        self.has_track = false;
        self.is_playing = false;
        self.clear_own_load();
        self.seeking = false;
        self.seek_target = None;
        // No render thread is left behind an exclusive refusal to own the stream. No ASIO refusal
        // ends its control thread: a newer stream may already be adopted there.
        if via == Bypass::Exclusive {
            self.exclusive.stream_id = None;
        }
        (had_track, was_playing)
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass/events.rs"]
mod tests;
