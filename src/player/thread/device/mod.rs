mod loss;
mod rebuild;

pub(super) use rebuild::OpenBy;

use super::PlayerThread;
#[cfg(not(target_os = "macos"))]
use super::bypass::{Bypass, BypassStart};
#[cfg(not(target_os = "macos"))]
use crate::player::MediaErrorCode;
#[cfg(target_os = "linux")]
use crate::player::alsa::AlsaDevice as SystemDevice;
#[cfg(not(target_os = "macos"))]
use crate::player::asio::host::AsioHandle;
#[cfg(any(not(target_os = "macos"), test))]
use crate::player::buffer::RamBuffer;
#[cfg(not(target_os = "macos"))]
use crate::player::exclusive::ExclusiveHandle;
#[cfg(target_os = "windows")]
use crate::player::wasapi::WasapiDevice as SystemDevice;
use crate::player::{DeviceErrorKind, OutputMode, PlayerEvent};
#[cfg(any(not(target_os = "macos"), test))]
use crate::state::RetainedTrack;
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::Ordering::Relaxed;

/// What a switch to a bypass output cuts, for the track to come back as it was.
#[cfg(not(target_os = "macos"))]
struct Interrupted {
    position: Option<f64>,
    was_playing: bool,
    was_seeking: bool,
}

/// How a mode switch brings back the track it tears down.
///
/// The bytes in memory are asked first. A held head restarts on them at the live position,
/// whether or not a source is retained: a DASH track retains none (`load_dash` publishes
/// `None`) and still switches like a cached one.
#[cfg(any(not(target_os = "macos"), test))]
pub(super) enum SwitchRearm {
    /// The head is held and its download stands: the new backend starts on it directly.
    Reuse(RamBuffer),
    /// The held bytes cannot serve: a fresh load of the retained source.
    Replay(RetainedTrack),
    /// Nothing to bring back here: the track ended, a newer load owns the session, or the bytes
    /// cannot serve with nothing retained. A load in flight is the one the new mode plays.
    AwaitLoad,
}

#[cfg(any(not(target_os = "macos"), test))]
impl SwitchRearm {
    pub(super) fn choose(current: Option<&RamBuffer>, retained: Option<RetainedTrack>) -> Self {
        match (current.filter(|buffer| buffer.is_reusable()), retained) {
            (Some(buffer), _) => Self::Reuse(buffer.clone()),
            (None, Some(retained)) => Self::Replay(retained),
            (None, None) => Self::AwaitLoad,
        }
    }

    /// `choose` for what the thread holds: a track that is gone brings nothing back.
    pub(super) fn for_held(held: Held<'_>, retained: Option<RetainedTrack>) -> Self {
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
#[cfg(any(not(target_os = "macos"), test))]
pub(super) enum Held<'a> {
    /// Live, or released and still the session's source.
    Track(&'a RamBuffer),
    Gone,
    /// No buffer at all.
    Unheld,
}

/// The facts `Held::of` reads, named so that two of them cannot trade places unseen.
#[cfg(any(not(target_os = "macos"), test))]
pub(super) struct HeldFacts<'a> {
    pub(super) buffer: Option<&'a RamBuffer>,
    pub(super) has_track: bool,
    pub(super) has_identity: bool,
    pub(super) load_in_flight: bool,
    /// `CURRENT_TRACK` was last published by the load that installed `buffer`.
    pub(super) published_by_buffer: bool,
}

#[cfg(any(not(target_os = "macos"), test))]
impl<'a> Held<'a> {
    pub(super) fn of(facts: HeldFacts<'a>) -> Self {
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

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// The switch took the pipeline down and nothing on this thread starts it again: the track
    /// is no longer loaded here, and whatever seek it carried died with its decoder.
    #[cfg(not(target_os = "macos"))]
    fn vacate_switched_track(&mut self) {
        self.has_track = false;
        self.is_playing = false;
        self.seeking = false;
        self.seek_target = None;
    }

    /// `SwitchRearm::Replay`: the replay is a new load and owns the load bookkeeping from here.
    #[cfg(not(target_os = "macos"))]
    fn replay_switched_track(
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
    #[cfg(not(target_os = "macos"))]
    fn await_load_after_switch(&mut self) {
        self.vacate_switched_track();
        crate::vprintln!(
            "[AUDIO] nothing to bring back (ended, superseded, or still loading); a load in flight plays in the new mode"
        );
    }

    /// `retained` is read first by the caller: read after the stamp, it could be a newer
    /// load's beside a stamp that still matches this buffer.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn switch_rearm(&self, retained: Option<RetainedTrack>) -> SwitchRearm {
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

    #[cfg(not(target_os = "macos"))]
    pub(super) fn held(&self) -> Held<'_> {
        Held::of(HeldFacts {
            buffer: self.current_buffer.as_ref(),
            has_track: self.has_track,
            has_identity: self.current_track_id.is_some(),
            load_in_flight: self.loading_gen.is_some(),
            published_by_buffer: self.buffer_load_gen.is_some_and(super::is_published_by),
        })
    }

    /// A release left the bytes in memory: a Play starts a bypass decoder on them, with no new
    /// load. `false`: no reusable buffer is held.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn play_released_buffer(&mut self) -> bool {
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
                None => !self.reap_asio_teardown_within(super::bypass::ASIO_DRAIN_WAIT),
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
    #[cfg(not(target_os = "macos"))]
    pub(super) fn play_held_in_shared(&mut self) -> bool {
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
    #[cfg(not(target_os = "macos"))]
    fn recommit_released_track(&self) {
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
    #[cfg(not(target_os = "macos"))]
    fn awaits_play(&self) -> bool {
        !self.has_track && !self.is_playing && matches!(self.held(), Held::Track(_))
    }

    #[cfg(not(target_os = "macos"))]
    fn reuse_in_shared(&mut self, position: Option<f64>, was_seeking: bool) {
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
    #[cfg(not(target_os = "macos"))]
    pub(super) fn announce_untaken_play(&self) {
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
    #[cfg(not(target_os = "macos"))]
    fn announce_held_length(&mut self) -> bool {
        let Some(buffer) = self.current_buffer.as_ref() else {
            return true;
        };
        let length = match buffer.header() {
            Some(header) => Ok(header.duration),
            None => super::output::probe_audio_format(buffer).map(|probe| probe.duration),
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

    /// A switch whose backend thread the OS refused: the track comes back in shared output with
    /// both bypass flags down (one left up with no handle would route Play and the poll nowhere).
    /// Not via `rearm_shared`: it reads the position in the slot of `via`, which never opened here.
    #[cfg(not(target_os = "macos"))]
    fn rearm_shared_after_refused_backend(&mut self, via: Bypass, cut: Interrupted) {
        let backend = via.tag();
        self.is_asio_mode = false;
        self.is_exclusive_mode = false;
        match self.switch_rearm(super::retained_track()) {
            SwitchRearm::Reuse(_) => {
                crate::vprintln!(
                    "{backend} spawn failed; rebuilding shared on the retained buffer"
                );
                self.reuse_in_shared(cut.position, cut.was_seeking);
            }
            // The held bytes cannot serve: the track is loaded again, as the siblings do.
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("{backend} spawn failed; re-arming shared");
                self.replay_switched_track(retained, cut.position, cut.was_playing);
            }
            SwitchRearm::AwaitLoad => self.await_load_after_switch(),
        }
    }

    /// Whether the current track is marked as one `mode` cannot play.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn skips_current_track(&self, mode: OutputMode) -> bool {
        Bypass::of(mode).is_some_and(|via| {
            self.current_track_id.is_some() && self.slot(via).skip_track == self.current_track_id
        })
    }

    /// A refusal is the answer of the device in use: a switch to another one forgets it.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn forget_refusals_of_another_device(&mut self, id: &str) {
        if self.current_device_id.as_deref().is_none_or(|it| it == id) {
            return;
        }
        // The default output and the device behind it are two ids of one device.
        if self.cpal_stream.is_some()
            && self.current_output_name.is_some()
            && self.outputs.resolved_name(id) == self.current_output_name
        {
            return;
        }
        self.exclusive.skip_track = None;
        self.asio.skip_track = None;
    }

    pub(super) fn handle_set_audio_device(&mut self, id: String, mode: OutputMode) {
        // The pick of another mode is newer than the one a refused track left waiting.
        #[cfg(not(target_os = "macos"))]
        self.retake.take_if(|via| Bypass::of(mode) != Some(*via));
        // An ASIO teardown is still draining driver-side: two driver instances
        // must never coexist and the old one still holds its KS claim: park
        // the switch (latest wins); poll_asio_teardown re-dispatches it.
        #[cfg(not(target_os = "macos"))]
        if self.asio_teardown.is_some() {
            self.pending_device_switch = Some((id, mode));
            return;
        }
        // Before the returns below, which record the new device and stop there.
        #[cfg(not(target_os = "macos"))]
        self.forget_refusals_of_another_device(&id);
        // No exclusive engine on macOS. Unreported, the refusal would leave TIDAL's switch
        // on a mode nobody applies; kept as asked, the mode would reopen the output at each play.
        #[cfg(target_os = "macos")]
        let mode = {
            if mode == OutputMode::Exclusive {
                (self.callback)(PlayerEvent::DeviceError(
                    DeviceErrorKind::ExclusiveModeNotAllowed,
                ));
            }
            OutputMode::Shared
        };
        #[cfg(target_os = "linux")]
        let mode = match mode {
            OutputMode::Asio => OutputMode::Shared,
            mode => mode,
        };
        // TIDAL re-emits player.devices.set (same device) right before play; rebuilding
        // here stops the decoder and reopens the output; the unpause reloads and reseeks.
        // No-op only while the shared stream is live (a dead one must still retry).
        #[cfg(not(target_os = "macos"))]
        let shared_reassert =
            mode == OutputMode::Shared && !self.is_asio_mode && !self.is_exclusive_mode;
        #[cfg(target_os = "macos")]
        let shared_reassert = mode == OutputMode::Shared;
        // A stream open on the default follows it: its name says only where it started, and a pick of
        // that device by name has to pin it there.
        let already_there = match (
            super::output::is_default_selector(&id),
            self.output_is_default,
        ) {
            (true, true) => true,
            (false, false) => self.current_output_name.as_deref() == Some(id.as_str()),
            _ => false,
        };
        if shared_reassert && self.has_track && self.cpal_stream.is_some() && already_there {
            self.current_device_id = Some(id);
            return;
        }
        #[cfg(not(target_os = "macos"))]
        {
            match mode {
                // Idempotent ASIO re-assert: TIDAL re-emits player.devices.set around play/track
                // changes. Already in ASIO mode, this must be a pure no-op: the decoder-cancel
                // below would kill the live decoder with no respawn, leaving the ring silent.
                OutputMode::Asio => {
                    if self.is_asio_mode {
                        self.current_device_id = Some(id);
                        return;
                    }
                }
                // Exclusive omits has_track (unlike shared): a track-change set arrives
                // after stop cleared it and re-arming would double-load. A handle dropped for a
                // device that would not open is spawned by the next Play or load.
                OutputMode::Exclusive => {
                    if self.is_exclusive_mode
                        && self.current_device_id.as_deref() == Some(id.as_str())
                    {
                        return;
                    }
                }
                OutputMode::Shared => {}
            }
        }
        self.apply_device_switch(id, mode);
    }

    /// The switch body past the idempotent no-op guards. The teardown poll
    /// re-dispatches a parked switch here directly: is_asio_mode stays true
    /// for the whole drain, and the guards above would no-op the replay (a
    /// parked switch back to ASIO would never respawn the handle).
    #[cfg_attr(target_os = "macos", expect(unused_variables))]
    pub(super) fn apply_device_switch(&mut self, id: String, mode: OutputMode) {
        // The fade's ring is attached to the stream about to be torn down.
        self.cancel_crossfade();
        #[cfg(not(target_os = "macos"))]
        {
            // Per-track mode skip: bail BEFORE retiring the live reader below. A mode this track
            // can't do must not kill the live decoder with nothing re-armed: that leaves silence
            // with stale is_playing/mode flags. `skip_track` says when the mark clears.
            if let Some(via) = Bypass::of(mode)
                && self.skips_current_track(mode)
            {
                // Several refusals set this mark, and each logs its own reason where it decides:
                // name the effect here, never a cause.
                crate::vprintln!(
                    "{} skip: this track plays shared, the next one takes the mode",
                    via.tag()
                );
                self.retake = Some(via);
                match self.engaged() {
                    // Kept in the other bypass, the next track would stay there too.
                    Some(left) if left != via => {
                        self.retire_bypass_reader(left);
                        self.bypass_to_shared(left, id);
                    }
                    _ => self.current_device_id = Some(id),
                }
                return;
            }
            // Retire any live exclusive/asio reader before the new stream contends
            // for the same buffer.
            self.retire_bypass_reader(Bypass::Exclusive);
            self.retire_bypass_reader(Bypass::Asio);

            match (Bypass::of(mode), self.engaged()) {
                (Some(Bypass::Asio), _) => return self.switch_to_asio(id),
                (Some(Bypass::Exclusive), _) => return self.switch_to_exclusive(id),
                (None, Some(left)) => return self.bypass_to_shared(left, id),
                (None, None) => {}
            }
        }

        self.current_device_id = Some(id.clone());
        self.rebuild_pipeline_at(self.effective_position(), OpenBy::pick(self.is_playing));
        crate::vprintln!("[AUDIO] Switched to device: {}", id);
    }

    /// Takes the current output down for a bypass one, and returns what that cuts.
    #[cfg(not(target_os = "macos"))]
    fn leave_for_bypass(&mut self, via: Bypass) -> Interrupted {
        // All read before stop_decode(), which clears the seek. The owning backend's live position
        // first: mid-switch the old mode flag is still true, and the cpal counter there reads a
        // frozen shared offset. resume_store is the cold fallback, unwritten past decoder EOF.
        let cut = Interrupted {
            position: self
                .live_position_secs()
                .or_else(|| {
                    self.current_track_id
                        .as_deref()
                        .and_then(|tid| self.resume_store.get(tid))
                })
                .map(|position| self.reopen_position(position)),
            was_playing: self.is_playing,
            was_seeking: self.seeking,
        };

        // A mixer move still queued is the level the gain below starts from; taken while the
        // stream still says which endpoint the session is on.
        #[cfg(target_os = "windows")]
        self.drain_session_events();
        self.stop_decode();
        self.retake = None;
        // A stale device-loss signal must not trigger a shared-cpal rebuild in a bypass mode.
        self.cpal_stream_error = None;

        // Windows seeds the gain from last_volume, never a live GetMasterVolume(): a fresh session
        // reports 1.0 whatever the real level, which would blast full scale. Below 100% the gain
        // breaks bit-perfect, the accepted price of a live slider.
        #[cfg(target_os = "windows")]
        let gain = f32::from_bits(self.last_volume.load(Relaxed));
        #[cfg(target_os = "linux")]
        let gain = f32::from_bits(self.volume.load(Relaxed));
        self.exclusive_gain.store(f32::to_bits(gain), Relaxed);
        crate::vprintln!("[VOLUME] {} gain seeded: {gain:.3}", via.name());
        // The level goes back to the software gain: shared output reopens at it, and keeps it if
        // the sync is turned off meanwhile.
        #[cfg(target_os = "windows")]
        self.drop_volume_sync();
        cut
    }

    /// Switch TO ASIO (radio: mutually exclusive with shared / WASAPI-exclusive).
    #[cfg(not(target_os = "macos"))]
    fn switch_to_asio(&mut self, id: String) {
        let cut = self.leave_for_bypass(Bypass::Asio);
        // `last_bypass_position` reads this slot once ASIO is left: it would answer for ASIO.
        self.exclusive.last_pos = None;
        // Radio: tear down a live exclusive handle, then (re)spawn the ASIO one.
        if let Some(old) = self.exclusive_handle.take() {
            old.shutdown();
        }
        self.is_exclusive_mode = false;
        if let Some(old) = self.asio_handle.take() {
            return self.park_behind_asio_teardown(old, id, OutputMode::Asio);
        }
        let Some(handle) = AsioHandle::spawn(
            self.exclusive_gain.clone(),
            self.normalization.clone(),
            Some(id.clone()),
        ) else {
            // The user asked for this device by name: the refusal is theirs to see.
            (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::AsioInitFailed));
            return self.rearm_shared_after_refused_backend(Bypass::Asio, cut);
        };
        self.is_asio_mode = true;
        self.asio_handle = Some(handle);
        self.resume_in_bypass(Bypass::Asio, id, cut);
    }

    #[cfg(not(target_os = "macos"))]
    fn switch_to_exclusive(&mut self, id: String) {
        let cut = self.leave_for_bypass(Bypass::Exclusive);
        // Radio: tear down a live ASIO handle first. Its teardown is
        // driver-timed and holds the KS claim the exclusive open needs:
        // park the switch, the poll re-dispatches it once drained.
        if let Some(old) = self.asio_handle.take() {
            return self.park_behind_asio_teardown(old, id, OutputMode::Exclusive);
        }
        self.is_asio_mode = false;
        // Not before the park above, whose switch reads it again. Kept past that, a Play on ASIO
        // later would replay an ended track from this position.
        self.asio.last_pos = None;
        if let Some(old) = self.exclusive_handle.take() {
            old.shutdown();
        }
        if !self.spawn_exclusive(&id) {
            // Not `ExclusiveModeNotAllowed`: the device was never asked, and that kind rewrites
            // the page's mode. With the pipeline gone, the track comes back shared.
            (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::Unknown));
            return self.rearm_shared_after_refused_backend(Bypass::Exclusive, cut);
        }
        self.resume_in_bypass(Bypass::Exclusive, id, cut);
    }

    /// `false`: the OS refused the thread, and the mode stays off.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn spawn_exclusive(&mut self, id: &str) -> bool {
        self.exclusive_handle = ExclusiveHandle::spawn::<SystemDevice>(
            id.to_string(),
            self.exclusive_gain.clone(),
            self.normalization.clone(),
        );
        self.is_exclusive_mode = self.exclusive_handle.is_some();
        self.is_exclusive_mode
    }

    /// Before a load starts: the output that refused the track before this one is asked again.
    #[cfg(not(target_os = "macos"))]
    pub(super) fn retake_output(&mut self) {
        let Some(via) = self.retake else {
            return;
        };
        // The same track again, or a switch parked behind a draining ASIO driver: that switch would
        // give the output up again.
        if self.slot(via).skip_track.is_some()
            || self.engaged().is_some()
            || self.pending_device_switch.is_some()
        {
            return;
        }
        let Some(id) = self.current_device_id.clone() else {
            return;
        };
        self.leave_for_bypass(via);
        crate::vprintln!("{} taken back after a track it refused", via.tag());
        match via {
            Bypass::Exclusive => {
                self.spawn_exclusive(&id);
            }
            // The start of the track opens its driver.
            Bypass::Asio => self.is_asio_mode = true,
        }
    }

    /// Brings the track back on the backend just spawned.
    #[cfg(not(target_os = "macos"))]
    fn resume_in_bypass(&mut self, via: Bypass, id: String, cut: Interrupted) {
        // A stale release timer from a prior session must not hand back the device just taken.
        self.slot_mut(via).release_at = None;
        // Asked again, the device answers again: a load that skipped the backend with its mode on
        // would build a shared pipeline that no Play reaches.
        self.slot_mut(via).skip_track = None;
        crate::vprintln!("[AUDIO] Switched to {} output: {id}", via.name());
        self.current_device_id = Some(id);

        if self.awaits_play() {
            self.slot_mut(via).last_pos = cut.position;
            return;
        }

        match self.switch_rearm(super::retained_track()) {
            // A reusable buffer feeds the decoder directly: no re-download, network or not. No new
            // load: clear the load bookkeeping.
            SwitchRearm::Reuse(buffer) => {
                self.clear_own_load();
                self.seeking = false;
                self.seek_target = None;
                // A seek queued while the old device was released, or the position of a load still
                // paused. Left armed, the next Play would seek there and never start the backend.
                let seek_to = self.take_start_position().or(cut.position);
                // A refused decoder ends the track itself: nothing is left to rebuild here.
                self.spawn_bypass_decoder(via, buffer, seek_to, !cut.was_playing);
                self.recommit_released_track();
            }
            // A fresh load, which handle_load routes to the output engaged.
            SwitchRearm::Replay(retained) => {
                self.replay_switched_track(retained, cut.position, cut.was_playing);
            }
            SwitchRearm::AwaitLoad => self.await_load_after_switch(),
        }
    }

    #[cfg(not(target_os = "macos"))]
    pub(super) fn bypass_to_shared(&mut self, via: Bypass, id: String) {
        match via {
            Bypass::Exclusive => {
                if let Some(old) = self.exclusive_handle.take() {
                    old.shutdown();
                }
                self.is_exclusive_mode = false;
            }
            Bypass::Asio => {
                if let Some(old) = self.asio_handle.take() {
                    return self.park_behind_asio_teardown(old, id, OutputMode::Shared);
                }
                self.is_asio_mode = false;
            }
        }
        self.current_device_id = Some(id);
        crate::vprintln!("[AUDIO] Switched back to shared mode (from {})", via.name());

        // This position is the held buffer's: a reuse takes it as it is, and a replay checks it
        // first. The source is CURRENT_TRACK's: a polled Stopped may have nulled current_track_id.
        let position = self.slot(via).last_pos;
        if self.awaits_play() {
            // Shared reads what a bypass output left in the exclusive slot.
            self.asio.last_pos = None;
            self.exclusive.last_pos = position;
            return;
        }
        let was_playing = self.is_playing;
        match self.switch_rearm(super::retained_track()) {
            // Rebuilt in place on the held bytes. A seek the backend never acked is re-armed
            // there, and the rebuilt decoder's ack settles it.
            SwitchRearm::Reuse(_) => self.reuse_in_shared(position, self.seeking),
            SwitchRearm::Replay(retained) => {
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => self.await_load_after_switch(),
        }
    }

    /// Driver-timed teardown: park the switch, the poll re-dispatches it.
    #[cfg(not(target_os = "macos"))]
    fn park_behind_asio_teardown(&mut self, old: AsioHandle, id: String, mode: OutputMode) {
        // The switch supersedes any pending idle release.
        self.asio.release_at = None;
        // Left armed through an unbounded drain, the watchdog ejects the track.
        #[cfg(target_os = "windows")]
        {
            self.asio_watchdog_at = None;
        }
        // No device is left to play on until the parked switch opens one.
        self.backend_live = false;
        self.asio_teardown = old.shutdown();
        self.pending_device_switch = Some((id, mode));
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/device.rs"]
mod tests;
