//! Bringing the track back after a switch or a release: on the bytes in memory, or by a new load.

#[cfg(not(target_os = "macos"))]
use super::rebuild::OpenBy;
use crate::player::buffer::RamBuffer;
#[cfg(not(target_os = "macos"))]
use crate::player::thread::PlayerThread;
#[cfg(not(target_os = "macos"))]
use crate::player::thread::bypass::BypassStart;
#[cfg(not(target_os = "macos"))]
use crate::player::{MediaErrorCode, OutputMode, PlayerEvent};
use crate::state::RetainedTrack;

/// How a mode switch brings back the track it tears down.
///
/// The bytes in memory are asked first. A held head restarts on them at the live position,
/// whether or not a source is retained: a DASH track retains none (`load_dash` publishes
/// `None`) and still switches like a cached one.
pub(in crate::player::thread) enum SwitchRearm {
    /// The head is held and its download stands: the new backend starts on it directly.
    Reuse(RamBuffer),
    /// The held bytes cannot serve: a fresh load of the retained source.
    Replay(RetainedTrack),
    /// Nothing to bring back here: the track ended, a newer load owns the session, or the bytes
    /// cannot serve with nothing retained. A load in flight is the one the new mode plays.
    AwaitLoad,
}

impl SwitchRearm {
    fn choose(current: Option<&RamBuffer>, retained: Option<RetainedTrack>) -> Self {
        match (current.filter(|buffer| buffer.is_reusable()), retained) {
            (Some(buffer), _) => Self::Reuse(buffer.clone()),
            (None, Some(retained)) => Self::Replay(retained),
            (None, None) => Self::AwaitLoad,
        }
    }

    /// `choose` for what the thread holds: a track that is gone brings nothing back.
    fn for_held(held: Held<'_>, retained: Option<RetainedTrack>) -> Self {
        match held {
            Held::Track(buffer) => Self::choose(Some(buffer), retained),
            Held::Gone => Self::AwaitLoad,
            Held::Unheld => Self::choose(None, retained),
        }
    }
}

/// What the thread holds for a mode switch to bring back. A buffer outliving its track is not a
/// track: once ended (no identity), or released and then superseded by a newer load, restarting
/// it would play what the listener left.
pub(in crate::player::thread) enum Held<'a> {
    /// Live, or released and still the session's source.
    Track(&'a RamBuffer),
    Gone,
    /// No buffer at all.
    Unheld,
}

/// The facts `Held::of` reads, named so that two of them cannot trade places unseen.
struct HeldFacts<'a> {
    buffer: Option<&'a RamBuffer>,
    has_track: bool,
    has_identity: bool,
    load_in_flight: bool,
    /// `CURRENT_TRACK` was last published by the load that installed `buffer`.
    published_by_buffer: bool,
}

impl<'a> Held<'a> {
    fn of(facts: HeldFacts<'a>) -> Self {
        let Some(buffer) = facts.buffer else {
            return Self::Unheld;
        };
        // A live backend plays it: whatever loads meanwhile, the listener hears this one.
        if facts.has_track {
            return Self::Track(buffer);
        }
        if !facts.has_identity || facts.load_in_flight || !facts.published_by_buffer {
            return Self::Gone;
        }
        Self::Track(buffer)
    }
}

#[cfg(not(target_os = "macos"))]
impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// The switch took the pipeline down and nothing on this thread starts it again: the track
    /// is no longer loaded here, and whatever seek it carried died with its decoder.
    fn vacate_switched_track(&mut self) {
        self.has_track = false;
        self.is_playing = false;
        self.seeking = false;
        self.seek_target = None;
    }

    /// `SwitchRearm::Replay`: the replay is a new load and owns the load bookkeeping from here.
    pub(super) fn replay_switched_track(
        &mut self,
        retained: RetainedTrack,
        position: Option<f64>,
        was_playing: bool,
    ) {
        // The load in flight is `retained`'s own: it lands on the new output, with its own Play.
        if self.replaced_by_a_load() && self.loading_gen == Some(retained.load_gen) {
            return self.await_load_after_switch();
        }
        self.vacate_switched_track();
        self.loading_gen = None;
        self.pending_play = None;
        // The caller measured the held track; `retained` may be a load still in flight.
        let position = self.resume_position(position, Some(&retained.track));
        (self.callback)(PlayerEvent::ReplayRequest {
            expected_gen: self.replayed_gen(&retained, was_playing),
            track: retained.track,
            position,
            play: was_playing,
        });
    }

    /// `SwitchRearm::AwaitLoad`: nothing superseded the load in flight, so its bookkeeping stays
    /// standing and a play arriving before it lands still defers to it.
    pub(super) fn await_load_after_switch(&mut self) {
        self.vacate_switched_track();
        crate::vprintln!(
            "[AUDIO] nothing to bring back (ended, superseded, or still loading); a load in flight plays in the new mode"
        );
    }

    /// `retained` is read first by the caller: read after the stamp, it could be a newer
    /// load's beside a stamp that still matches this buffer.
    pub(in crate::player::thread) fn switch_rearm(
        &self,
        retained: Option<RetainedTrack>,
    ) -> SwitchRearm {
        match SwitchRearm::for_held(self.held(), retained.clone()) {
            // With its length still awaited, only a whole buffer is reused: `announce_held_length`
            // reads that one without waiting. A track that a newer load replaced before it was
            // heard is not reused at all.
            SwitchRearm::Reuse(buffer)
                if !self.duration_announced
                    && (!buffer.is_complete() || self.replaced_by_a_load()) =>
            {
                SwitchRearm::choose(None, retained)
            }
            other => other,
        }
    }

    pub(in crate::player::thread) fn held(&self) -> Held<'_> {
        Held::of(HeldFacts {
            buffer: self.current_buffer.as_ref(),
            has_track: self.has_track,
            has_identity: self.current_track_id.is_some(),
            load_in_flight: self.loading_gen.is_some(),
            published_by_buffer: self
                .buffer_load_gen
                .is_some_and(crate::player::thread::is_published_by),
        })
    }

    /// A release left the bytes in memory: a Play starts a bypass decoder on them, with no new
    /// load. `false`: no reusable buffer is held.
    pub(in crate::player::thread) fn play_released_buffer(&mut self) -> bool {
        if self.engaged().is_none() {
            return false;
        }
        let SwitchRearm::Reuse(buffer) = self.switch_rearm(None) else {
            return false;
        };
        // Behind a parked ASIO switch, or a driver draining past the wait, a start gives ASIO up
        // and plays nothing: the switch parked here starts the track instead, playing.
        let owed_to_switch = self.is_asio_mode
            && self.asio_handle.is_none()
            && match self.pending_device_switch.as_ref().map(|(_, mode)| *mode) {
                Some(mode) => mode == OutputMode::Asio,
                None => {
                    !self.reap_asio_teardown_within(crate::player::thread::bypass::ASIO_DRAIN_WAIT)
                }
            };
        if owed_to_switch && let Some(device) = self.current_device_id.clone() {
            self.pending_device_switch
                .get_or_insert((device, OutputMode::Asio));
            self.is_playing = true;
            self.governor.buffer_progress().set_playback_active(true);
            return true;
        }
        // Where the release left it: a queued seek outranks this slot.
        self.pending_resume_seek = self.last_bypass_position();
        let started = self.start_bypass(buffer, false) != BypassStart::NotEngaged;
        if started {
            self.recommit_released_track();
            self.governor.buffer_progress().set_playback_active(true);
        }
        started
    }

    /// A Play in shared on a track that a bypass output released: the bytes in memory play here,
    /// with no new load. `false`: they cannot be reused.
    pub(in crate::player::thread) fn play_held_in_shared(&mut self) -> bool {
        if !matches!(self.switch_rearm(None), SwitchRearm::Reuse(_)) {
            return false;
        }
        self.is_playing = true;
        self.governor.buffer_progress().set_playback_active(true);
        let position = self.take_start_position();
        self.reuse_in_shared(position.or(self.last_bypass_position()), false);
        true
    }

    /// Commits the track again: the release dropped that, and a same-track re-assert reads it. A
    /// refused start has already ended the track, and nothing is committed then.
    pub(super) fn recommit_released_track(&self) {
        if self.has_track
            && let Some(id) = self.current_track_id.clone()
        {
            self.set_committed_track(Some(crate::player::track_identity::CommittedTrack {
                id,
                format: self.current_format.clone(),
            }));
        }
    }

    /// Released, by a lost device or an idle one, and paused: only the next Play opens an output. A
    /// device just plugged back is missing or refuses to open for a moment, and TIDAL answers that
    /// error with a STOP.
    pub(super) fn awaits_play(&self) -> bool {
        !self.has_track && !self.is_playing && matches!(self.held(), Held::Track(_))
    }

    pub(super) fn reuse_in_shared(&mut self, position: Option<f64>, was_seeking: bool) {
        // Neither moves in shared output, and no load follows to clear them: a later Play would
        // start where the switch happened.
        self.exclusive.last_pos = None;
        self.asio.last_pos = None;
        let seek_to = self
            .take_start_position()
            .or(position)
            .or_else(|| {
                self.current_track_id
                    .as_deref()
                    .and_then(|tid| self.resume_store.get(tid))
            })
            .unwrap_or(0.0);
        if !self.duration_announced && !self.announce_held_length() {
            return;
        }
        // A bypass output never moved the shared counter, which a refused rebuild keeps.
        self.set_played_position(seek_to);
        let by = OpenBy::pick(self.is_playing);
        match self.rebuild_held_pipeline(seek_to, by, was_seeking) {
            // No backend announces shared output. A starved reader is told by its recovery,
            // a seek by its settle.
            Ok(()) => {
                self.recommit_released_track();
                if self.is_playing && !was_seeking && !self.buffer_stalled {
                    (self.callback)(PlayerEvent::StateChange(
                        crate::player::PlaybackState::Active,
                        self.current_seq,
                    ));
                }
            }
            // Nothing plays: told as a pause, and the listener's next Play rebuilds.
            Err(refused) => {
                crate::vprintln!(
                    "[AUDIO] shared rebuild refused ({}); Play retries",
                    refused.kind.as_str()
                );
                if self.is_playing {
                    self.announce_untaken_play();
                    self.handle_pause();
                }
                // Released: a device picked next waits for the Play (`awaits_play`).
                self.has_track = false;
                self.set_committed_track(None);
                // A device just plugged back refuses every format, in shared too: an earlier
                // refusal said nothing about the track's format.
                self.exclusive.skip_track = None;
                self.asio.skip_track = None;
                self.exclusive.last_pos = Some(seek_to);
                self.answer_abandoned_seek(was_seeking.then_some(seek_to));
            }
        }
    }

    /// Said before the pause of a Play that no output took. TIDAL's button shows that Play from the
    /// click, and its player drops a `paused` that follows no `active`: the button would stay on
    /// pause, and the listener's next click would pause. Not while a newer load is on its way: the
    /// page would take it for that track's start.
    pub(in crate::player::thread) fn announce_untaken_play(&self) {
        if self.replaced_by_a_load() {
            return;
        }
        (self.callback)(PlayerEvent::StateChange(
            crate::player::PlaybackState::Active,
            self.current_seq,
        ));
    }

    /// The backend went before the track's length reached the page, which still awaits it. Such a
    /// track is whole in memory (`switch_rearm`): its header is read without waiting. `false`: it
    /// cannot be read, and the track has ended.
    fn announce_held_length(&mut self) -> bool {
        let Some(buffer) = self.current_buffer.as_ref() else {
            return true;
        };
        let length = match buffer.header() {
            Some(header) => Ok(header.duration),
            None => crate::player::thread::output::probe_audio_format(buffer)
                .map(|probe| probe.duration),
        };
        match length {
            Ok(secs) => {
                self.announce_length(secs);
                true
            }
            Err(e) => {
                self.end_failed_track(e, MediaErrorCode::UnreadableFile, None);
                false
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/device/rearm.rs"]
mod tests;
