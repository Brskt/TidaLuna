use super::PlayerThread;
use super::decode::{DecodeThreadConfig, spawn_decode_thread};
use super::output::open_output_stream;
#[cfg(target_os = "windows")]
use crate::player::MediaErrorCode;
use crate::player::buffer::RamBuffer;
use crate::player::{DeviceErrorKind, OutputMode, PlayerEvent};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;

#[cfg(target_os = "windows")]
use crate::player::asio::host::AsioHandle;
#[cfg(target_os = "windows")]
use crate::player::wasapi::ExclusiveHandle;
#[cfg(any(target_os = "windows", test))]
use crate::state::RetainedTrack;

/// What decides whether a default that appeared reopens a System Default output lost with no
/// device left; named fields keep two of them from trading places unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ReopenFacts {
    /// The loss that left no device armed the reopen, and nothing took it since.
    pub(super) armed: bool,
    pub(super) stream_open: bool,
    pub(super) output_is_default: bool,
    pub(super) has_track: bool,
    /// A Play with no device announced Active then NotFound; the SDK answers with a STOP.
    pub(super) is_playing: bool,
    /// A load opens its own stream.
    pub(super) load_in_flight: bool,
    pub(super) orphaned: bool,
    /// Exclusive or ASIO holds the output, or a switch is parked behind a teardown.
    pub(super) bypass_busy: bool,
}

impl ReopenFacts {
    pub(super) fn allow(self) -> bool {
        self.armed
            && !self.stream_open
            && self.output_is_default
            && self.has_track
            && !self.is_playing
            && !self.load_in_flight
            && !self.orphaned
            && !self.bypass_busy
    }
}

/// Who asked for an output to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum OpenBy {
    /// The page, or a rebuild it is owed an answer for.
    Request,
    /// `reopen_lost_default_output`, on a device event nobody asked about.
    AutoReopen,
}

impl OpenBy {
    /// Whether a failed open reaches the listener. An automatic reopen stays armed and silent
    /// instead: the next device event or Play retries, and nobody asked for it.
    pub(super) fn reports_failure(self) -> bool {
        match self {
            Self::Request => true,
            Self::AutoReopen => false,
        }
    }
}

/// A rebuild whose open failed after its teardown had already run.
#[derive(Debug, Clone, Copy, PartialEq)]
struct Refused {
    /// Already reported, unless the open was automatic.
    kind: DeviceErrorKind,
    /// The position heard before the teardown cleared a seek in flight, when no reported error
    /// answers that seek: TIDAL meets a requested open's error with a STOP, which settles it.
    unanswered_seek: Option<f64>,
}

/// How a mode switch brings back the track it tears down.
///
/// The bytes in memory are asked first. A held head restarts on them at the live position,
/// whether or not a source is retained: a DASH track retains none (`load_dash` publishes
/// `None`) and still switches like a cached one.
#[cfg(any(target_os = "windows", test))]
pub(super) enum SwitchRearm {
    /// The head is held and its download stands: the new backend starts on it directly.
    Reuse(RamBuffer),
    /// The held bytes cannot serve: a fresh load of the retained source.
    Replay(RetainedTrack),
    /// Nothing to bring back here: the track ended, a newer load owns the session, or the bytes
    /// cannot serve with nothing retained. A load in flight is the one the new mode plays.
    AwaitLoad,
}

#[cfg(any(target_os = "windows", test))]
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
#[cfg(any(target_os = "windows", test))]
pub(super) enum Held<'a> {
    /// Live, or released and still the session's source.
    Track(&'a RamBuffer),
    Gone,
    /// No buffer at all.
    Unheld,
}

/// The facts `Held::of` reads, named so that two of them cannot trade places unseen.
#[cfg(any(target_os = "windows", test))]
pub(super) struct HeldFacts<'a> {
    pub(super) buffer: Option<&'a RamBuffer>,
    pub(super) has_track: bool,
    pub(super) has_identity: bool,
    pub(super) load_in_flight: bool,
    /// `CURRENT_TRACK` was last published by the load that installed `buffer`.
    pub(super) published_by_buffer: bool,
}

#[cfg(any(target_os = "windows", test))]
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
    #[cfg(target_os = "windows")]
    fn vacate_switched_track(&mut self) {
        self.has_track = false;
        self.is_playing = false;
        self.seeking = false;
        self.seek_target = None;
    }

    /// `SwitchRearm::Replay`: the replay is a new load and owns the load bookkeeping from here.
    #[cfg(target_os = "windows")]
    fn replay_switched_track(
        &mut self,
        retained: RetainedTrack,
        position: Option<f64>,
        was_playing: bool,
    ) {
        self.vacate_switched_track();
        self.loading_gen = None;
        self.pending_play = None;
        // The caller measured the held track; `retained` may be a load still in flight.
        let position = self.resume_position(position, Some(&retained.track));
        (self.callback)(PlayerEvent::ReplayRequest {
            track: retained.track,
            expected_gen: retained.load_gen,
            position,
            play: was_playing,
        });
    }

    /// `SwitchRearm::AwaitLoad`: nothing superseded the load in flight, so its bookkeeping stays
    /// standing and a play arriving before it lands still defers to it.
    #[cfg(target_os = "windows")]
    fn await_load_after_switch(&mut self) {
        self.vacate_switched_track();
        crate::vprintln!(
            "[AUDIO] nothing to bring back (ended, superseded, or still loading); a load in flight plays in the new mode"
        );
    }

    /// `retained` is read first by the caller: read after the stamp, it could be a newer
    /// load's beside a stamp that still matches this buffer.
    #[cfg(target_os = "windows")]
    pub(super) fn switch_rearm(&self, retained: Option<RetainedTrack>) -> SwitchRearm {
        match SwitchRearm::for_held(self.held(), retained.clone()) {
            // Only a load announces a length the page still awaits.
            SwitchRearm::Reuse(buffer) if !self.duration_announced && !buffer.is_complete() => {
                SwitchRearm::choose(None, retained)
            }
            other => other,
        }
    }

    #[cfg(target_os = "windows")]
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
    #[cfg(target_os = "windows")]
    pub(super) fn play_released_buffer(&mut self) -> bool {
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
        self.pending_resume_seek = if self.is_asio_mode {
            self.last_asio_pos
        } else {
            self.last_exclusive_pos
        };
        let idle = super::bypass::BypassStart::NotEngaged;
        let started = self.start_asio_playback(buffer.clone(), false) != idle
            || self.start_exclusive_playback(buffer, false) != idle;
        if started {
            self.recommit_released_track();
            self.governor.buffer_progress().set_playback_active(true);
        }
        started
    }

    /// Commits the track again: the release dropped that, and a same-track re-assert reads it. A
    /// refused start has already ended the track, and nothing is committed then.
    #[cfg(target_os = "windows")]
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

    /// `SwitchRearm::Reuse` into shared output, a released track included: its pipeline is gone
    /// and the rebuild installs it again, paused at its position. A released track whose rebuild is
    /// refused ends, else the listener's Play would meet nothing to resume.
    #[cfg(target_os = "windows")]
    fn reuse_in_shared(&mut self, position: Option<f64>, was_seeking: bool) {
        // Neither moves in shared output, and no load follows to clear them: a later Play would
        // start where the switch happened.
        self.last_exclusive_pos = None;
        self.last_asio_pos = None;
        let released = !self.has_track;
        let seek_to = self
            .take_user_seek_override()
            .or(position)
            .or_else(|| {
                self.current_track_id
                    .as_deref()
                    .and_then(|tid| self.resume_store.get(tid))
            })
            .unwrap_or(0.0);
        // A bypass output never moved the shared counter, which a refused rebuild keeps.
        self.set_played_position(seek_to);
        match self.rebuild_held_pipeline(seek_to, OpenBy::Request, was_seeking) {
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
            Err(refused) if released => self.end_failed_track(
                "shared output refused a released track".into(),
                MediaErrorCode::UnreadableFile,
                Some(refused.kind),
            ),
            // Nothing plays: told as a pause, and the listener's next Play rebuilds.
            Err(refused) => {
                crate::vprintln!(
                    "[AUDIO] shared rebuild refused ({}); Play retries",
                    refused.kind.as_str()
                );
                if self.is_playing {
                    self.handle_pause();
                }
                self.answer_abandoned_seek(was_seeking.then_some(seek_to));
            }
        }
    }

    /// A switch whose backend thread the OS refused: the track comes back in shared output with
    /// both bypass flags down (one left up with no handle would route Play and the poll nowhere).
    /// Not via `rearm_shared_after_asio_failure`, whose `last_asio_pos` is stale once ASIO was left.
    #[cfg(target_os = "windows")]
    fn rearm_shared_after_refused_backend(
        &mut self,
        backend: &str,
        position: Option<f64>,
        was_playing: bool,
        was_seeking: bool,
    ) {
        self.is_asio_mode = false;
        self.is_exclusive_mode = false;
        match self.switch_rearm(super::retained_track()) {
            SwitchRearm::Reuse(_) => {
                crate::vprintln!(
                    "{backend} spawn failed; rebuilding shared on the retained buffer"
                );
                self.reuse_in_shared(position, was_seeking);
            }
            // The held bytes cannot serve: the track is loaded again, as the siblings do.
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("{backend} spawn failed; re-arming shared");
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => self.await_load_after_switch(),
        }
    }

    /// Whether the current track is marked as one `mode` cannot play.
    #[cfg(target_os = "windows")]
    pub(super) fn skips_current_track(&self, mode: OutputMode) -> bool {
        let marked = match mode {
            OutputMode::Asio => &self.asio_skip_track,
            OutputMode::Exclusive => &self.exclusive_skip_track,
            OutputMode::Shared => return false,
        };
        self.current_track_id.is_some() && *marked == self.current_track_id
    }

    pub(super) fn handle_set_audio_device(&mut self, id: String, mode: OutputMode) {
        // An ASIO teardown is still draining driver-side: two driver instances
        // must never coexist and the old one still holds its KS claim: park
        // the switch (latest wins); poll_asio_teardown re-dispatches it.
        #[cfg(target_os = "windows")]
        if self.asio_teardown.is_some() {
            self.pending_device_switch = Some((id, mode));
            return;
        }
        // Only Windows has an exclusive engine. Unreported, the refusal would leave TIDAL's switch
        // on a mode nobody applies; kept as asked, the mode would reopen the output at each play.
        #[cfg(not(target_os = "windows"))]
        let mode = {
            if mode == OutputMode::Exclusive {
                (self.callback)(PlayerEvent::DeviceError(
                    DeviceErrorKind::ExclusiveModeNotAllowed,
                ));
            }
            OutputMode::Shared
        };
        // TIDAL re-emits player.devices.set (same device) right before play; rebuilding
        // here stops the decoder and reopens the output; the unpause reloads and reseeks.
        // No-op only while the shared stream is live (a dead one must still retry).
        #[cfg(target_os = "windows")]
        let shared_reassert =
            mode == OutputMode::Shared && !self.is_asio_mode && !self.is_exclusive_mode;
        #[cfg(not(target_os = "windows"))]
        let shared_reassert = mode == OutputMode::Shared;
        // No-op only if the request resolves to the open device, whatever its
        // follow-class (see output_is_default). Fast-path id == the open name to
        // skip the resolve.
        let requested_is_default = super::output::is_default_selector(&id);
        if shared_reassert
            && self.has_track
            && self.cpal_stream.is_some()
            && self.current_output_name.is_some()
            && (self.current_output_name.as_deref() == Some(id.as_str())
                || self.outputs.resolved_name(&id).as_deref()
                    == self.current_output_name.as_deref())
        {
            // Same physical device: no rebuild, even across an id-class flip. A System
            // Default pick sends "auto" for the device already open when that device is
            // the OS default, and picking it back by name flips the class again; gating
            // on `requested_is_default == output_is_default` would force a rebuild that
            // raced effective_position() to a stale zero and restarted the track. Adopt the
            // new id AND its follow-class, keeping a later default-device change handled.
            self.current_device_id = Some(id);
            self.output_is_default = requested_is_default;
            return;
        }
        #[cfg(target_os = "windows")]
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
                // after stop cleared it and re-arming would double-load. is_exclusive_mode
                // implies a live handle; a dead pipeline still re-arms.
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
    #[cfg_attr(not(target_os = "windows"), expect(unused_variables))]
    pub(super) fn apply_device_switch(&mut self, id: String, mode: OutputMode) {
        // The fade's ring is attached to the stream about to be torn down.
        self.cancel_crossfade();
        #[cfg(target_os = "windows")]
        {
            // Per-track mode skip: bail BEFORE retiring the live reader below. Toggling to
            // a mode this track can't do (e.g. ASIO while it plays in exclusive due to
            // asio_skip_track) must not kill the live decoder with nothing re-armed: that
            // leaves silence with stale is_playing/mode flags. Keep the current backend
            // playing; the skip clears on the next different-track load.
            match mode {
                OutputMode::Asio if self.skips_current_track(mode) => {
                    self.current_device_id = Some(id);
                    // A rate rejection and the progress watchdog both set this flag, and each
                    // logs its own reason where it decides: name the effect here, never a cause.
                    crate::vprintln!(
                        "[ASIO] skip: this track is marked to play shared; keeping the current output"
                    );
                    return;
                }
                OutputMode::Exclusive if self.skips_current_track(mode) => {
                    self.current_device_id = Some(id);
                    crate::vprintln!(
                        "[WASAPI] skip: device can't do this track's format in exclusive; keeping the current output"
                    );
                    return;
                }
                OutputMode::Asio | OutputMode::Exclusive | OutputMode::Shared => {}
            }
            // Retire any live exclusive/asio reader before the new stream contends
            // for the same buffer.
            super::retire_reader(
                &mut self.exclusive_stream_cancel,
                self.current_buffer.as_ref(),
            );
            super::retire_reader(&mut self.asio_stream_cancel, self.current_buffer.as_ref());

            match mode {
                OutputMode::Asio => return self.switch_to_asio(id, mode),
                OutputMode::Exclusive => return self.switch_to_exclusive(id, mode),
                OutputMode::Shared => {
                    if self.is_exclusive_mode {
                        return self.exclusive_to_shared(id);
                    }
                    if self.is_asio_mode {
                        return self.asio_to_shared(id, mode);
                    }
                }
            }
        }

        self.current_device_id = Some(id.clone());
        self.rebuild_pipeline_at(self.effective_position(), OpenBy::Request);
        crate::vprintln!("[AUDIO] Switched to device: {}", id);
    }

    /// Switch TO ASIO (radio: mutually exclusive with shared / WASAPI-exclusive).
    #[cfg(target_os = "windows")]
    fn switch_to_asio(&mut self, id: String, mode: OutputMode) {
        // Reaching here is a real shared/exclusive -> ASIO switch (the idempotent
        // re-assert and the per-track skip both return before the readers are retired).
        let was_playing = self.is_playing;
        // Before stop_decode() clears it: a spawn refused below falls back to shared, which
        // re-arms the seek this teardown cut.
        let was_seeking = self.seeking;
        // The owning backend's live position first: mid-switch the old mode flag is
        // still true, and the cpal counter there reads a frozen shared offset.
        // resume_store is the cold fallback, 200ms-sampled, unwritten past decoder EOF.
        let position = self.live_position_secs().or_else(|| {
            self.current_track_id
                .as_deref()
                .and_then(|tid| self.resume_store.get(tid))
        });

        // A mixer move still queued is the level the gain below starts from; taken while the
        // stream still says which endpoint the session is on.
        self.drain_session_events();
        self.stop_decode();
        self.cpal_stream_error = None;

        // ASIO bypasses the OS mixer: seed the shared digital gain from the
        // app's own volume state (last_volume), NOT a live GetMasterVolume()
        // query: a fresh session reports 1.0 regardless of the real level (MS
        // docs), which would blast full scale. Matches JUCE/foobar/JRiver --
        // exclusive/ASIO gain comes from app state, never a session read.
        let gain = f32::from_bits(self.last_volume.load(Relaxed));
        self.exclusive_gain.store(f32::to_bits(gain), Relaxed);
        crate::vprintln!("[VOLUME] asio gain seeded: {gain:.3}");
        self.volume_sync = None;
        self.volume_rx = None;

        // Radio: tear down a live exclusive handle, then (re)spawn the ASIO one.
        if let Some(old) = self.exclusive_handle.take() {
            old.shutdown();
        }
        self.is_exclusive_mode = false;
        if let Some(old) = self.asio_handle.take() {
            return self.park_behind_asio_teardown(old, id, mode);
        }
        let Some(handle) = AsioHandle::spawn(
            self.exclusive_gain.clone(),
            self.normalization.clone(),
            Some(id.clone()),
        ) else {
            // The user asked for this device by name: the refusal is theirs to see.
            (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::AsioInitFailed));
            // The decoder and the cpal stream are already gone here: returning bare would
            // leave `has_track`/`is_playing` naming a track with no backend, and nothing
            // polls for that. Fall back like exclusive_to_shared and asio_to_shared.
            return self.rearm_shared_after_refused_backend(
                "[ASIO]",
                position,
                was_playing,
                was_seeking,
            );
        };
        self.is_asio_mode = true;
        // Drop any stale release timer from a prior ASIO session; a fresh
        // engagement can't fire it and shut down the handle we just spawned.
        self.asio_release_at = None;
        self.asio_handle = Some(handle);
        self.current_device_id = Some(id.clone());

        // A reusable buffer feeds the ASIO decoder directly: no re-download, network or not.
        // No new load: clear the load bookkeeping.
        match self.switch_rearm(super::retained_track()) {
            SwitchRearm::Reuse(buffer) => {
                self.loading_gen = None;
                self.pending_play = None;
                crate::vprintln!("[AUDIO] Switched to ASIO output (retained buffer)");
                // The seek queued while the old device was released is still pending,
                // and this spawn is its last reader: nothing downstream looks at it.
                let seek_to = self.take_user_seek_override().or(position);
                // A refused decoder ends the track itself: nothing is left to rebuild here.
                self.spawn_asio_decoder(buffer, seek_to, !was_playing);
                self.recommit_released_track();
            }
            // A fresh load, which handle_load routes to ASIO: is_asio_mode is set.
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("[AUDIO] Switched to ASIO output");
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => {
                crate::vprintln!("[AUDIO] Switched to ASIO output");
                self.await_load_after_switch();
            }
        }
    }

    #[cfg(target_os = "windows")]
    fn switch_to_exclusive(&mut self, id: String, mode: OutputMode) {
        // (The per-track format skip returns in apply_device_switch, before the readers
        // are retired.)
        // The owning backend's live position first: an ASIO-to-exclusive switch runs
        // with is_asio_mode still true; the cpal counter would be a frozen shared
        // offset. resume_store is the cold fallback. Carried on the ReplayRequest
        // below (or the retained-buffer reuse), applied at the exclusive spawn.
        let was_playing = self.is_playing;
        // Before stop_decode() clears it: a spawn refused below falls back to shared, which
        // re-arms the seek this teardown cut.
        let was_seeking = self.seeking;
        let position = self.live_position_secs().or_else(|| {
            self.current_track_id
                .as_deref()
                .and_then(|tid| self.resume_store.get(tid))
        });

        // A mixer move still queued is the level the gain below starts from; taken while the
        // stream still says which endpoint the session is on.
        self.drain_session_events();
        self.stop_decode();
        // Drop the shared-stream error flag: a stale device-loss signal must not
        // trigger a shared-cpal rebuild while we are in exclusive mode.
        self.cpal_stream_error = None;

        // Exclusive bypasses the OS mixer: seed the render's digital gain
        // from the app's own volume state (last_volume), NOT a live
        // GetMasterVolume() query: a fresh session reports 1.0 regardless of
        // the real level (MS docs), which would blast full scale. Breaks
        // bit-perfect <100%, an accepted tradeoff for a live slider.
        let gain = f32::from_bits(self.last_volume.load(Relaxed));
        self.exclusive_gain.store(f32::to_bits(gain), Relaxed);
        crate::vprintln!("[VOLUME] exclusive gain seeded: {gain:.3}");

        self.volume_sync = None;
        self.volume_rx = None;

        // Radio: tear down a live ASIO handle first. Its teardown is
        // driver-timed and holds the KS claim the exclusive open needs:
        // park the switch, the poll re-dispatches it once drained.
        if let Some(old) = self.asio_handle.take() {
            return self.park_behind_asio_teardown(old, id, mode);
        }
        self.is_asio_mode = false;
        if let Some(old) = self.exclusive_handle.take() {
            old.shutdown();
        }
        let Some(handle) = ExclusiveHandle::spawn(
            id.clone(),
            self.exclusive_gain.clone(),
            self.normalization.clone(),
        ) else {
            // Not `ExclusiveModeNotAllowed`: the device was never asked, and that kind rewrites
            // the page's mode. With the pipeline gone, the track comes back shared.
            (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::Unknown));
            return self.rearm_shared_after_refused_backend(
                "[WASAPI]",
                position,
                was_playing,
                was_seeking,
            );
        };
        self.is_exclusive_mode = true;
        // Drop any stale release timer from a prior exclusive session; a fresh
        // engagement can't fire it and release the device we just acquired.
        self.exclusive_release_at = None;
        self.exclusive_handle = Some(handle);
        self.current_device_id = Some(id.clone());

        // A reusable buffer feeds the exclusive decoder directly: no re-download, network or not.
        match self.switch_rearm(super::retained_track()) {
            SwitchRearm::Reuse(buffer) => {
                self.loading_gen = None;
                self.pending_play = None;
                self.seeking = false;
                self.seek_target = None;
                crate::vprintln!(
                    "[AUDIO] Switched to exclusive WASAPI (retained buffer): {}",
                    id
                );
                // Same as in switch_to_asio: this spawn is the last reader of a seek
                // queued while the old device was released.
                let seek_to = self.take_user_seek_override().or(position);
                // A refused decoder ends the track itself: nothing is left to rebuild here.
                self.spawn_exclusive_decoder(buffer, seek_to, !was_playing);
                self.recommit_released_track();
            }
            // A fresh load, which handle_load routes to exclusive: is_exclusive_mode is set.
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("[AUDIO] Switched to exclusive WASAPI: {}", id);
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => {
                crate::vprintln!("[AUDIO] Switched to exclusive WASAPI: {}", id);
                self.await_load_after_switch();
            }
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn exclusive_to_shared(&mut self, id: String) {
        if let Some(old) = self.exclusive_handle.take() {
            old.shutdown();
        }
        self.is_exclusive_mode = false;
        self.current_device_id = Some(id);

        // This position is the held buffer's: a reuse takes it as it is, and a replay checks it
        // first. The source is CURRENT_TRACK's: a polled Stopped may have nulled current_track_id.
        let position = self.last_exclusive_pos;
        let retained = super::retained_track();

        // Reuse the retained buffer where it can serve: rebuild the shared pipeline on it
        // in place (the device-switch path), no network re-download. A seek the exclusive
        // handle never acked is re-armed there, and the rebuilt decoder's ack settles it.
        let was_playing = self.is_playing;
        match self.switch_rearm(retained) {
            SwitchRearm::Reuse(_) => {
                crate::vprintln!("[AUDIO] Switched back to shared mode (retained buffer)");
                self.reuse_in_shared(position, self.seeking);
            }
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("[AUDIO] Switched back to shared mode");
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => {
                crate::vprintln!("[AUDIO] Switched back to shared mode");
                self.await_load_after_switch();
            }
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn asio_to_shared(&mut self, id: String, mode: OutputMode) {
        if let Some(old) = self.asio_handle.take() {
            return self.park_behind_asio_teardown(old, id, mode);
        }
        self.is_asio_mode = false;
        self.current_device_id = Some(id);

        // As in `exclusive_to_shared`.
        let position = self.last_asio_pos;
        let retained = super::retained_track();

        let was_playing = self.is_playing;
        match self.switch_rearm(retained) {
            SwitchRearm::Reuse(_) => {
                crate::vprintln!(
                    "[AUDIO] Switched back to shared mode (from ASIO, retained buffer)"
                );
                self.reuse_in_shared(position, self.seeking);
            }
            SwitchRearm::Replay(retained) => {
                crate::vprintln!("[AUDIO] Switched back to shared mode (from ASIO)");
                self.replay_switched_track(retained, position, was_playing);
            }
            SwitchRearm::AwaitLoad => {
                crate::vprintln!("[AUDIO] Switched back to shared mode (from ASIO)");
                self.await_load_after_switch();
            }
        }
    }

    /// Driver-timed teardown: park the switch, the poll re-dispatches it.
    #[cfg(target_os = "windows")]
    fn park_behind_asio_teardown(&mut self, old: AsioHandle, id: String, mode: OutputMode) {
        // The switch supersedes any pending idle release.
        self.asio_release_at = None;
        // apply_device_switch retired this reader; a send would queue for nobody.
        self.asio_seek_tx = None;
        // Left armed through an unbounded drain, the watchdog ejects the track.
        self.asio_watchdog_at = None;
        // No device is left to play on until the parked switch opens one.
        self.backend_live = false;
        self.asio_teardown = old.shutdown();
        self.pending_device_switch = Some((id, mode));
    }

    /// Tear down the cpal stream and rebuild the pipeline on the resolved device at
    /// `position`, preserving play state. No-op when no track is loaded. Shared by
    /// manual device switching and device-loss recovery. A refused rebuild leaves the track
    /// held: the listener's next Play rebuilds again (`recover_audio_device`).
    fn rebuild_pipeline_at(&mut self, position: f64, by: OpenBy) {
        if !self.has_track {
            return;
        }
        if let Err(refused) = self.rebuild_held_pipeline(position, by, self.seeking) {
            crate::vprintln!(
                "[AUDIO] rebuild refused ({}); Play retries",
                refused.kind.as_str()
            );
            self.answer_abandoned_seek(refused.unanswered_seek);
        }
    }

    /// Rebuild the held buffer's pipeline at `position`. `was_seeking` is read before any
    /// teardown, like `was_playing`: only a rebuild that interrupted a real transport seek may
    /// re-announce one.
    fn rebuild_held_pipeline(
        &mut self,
        position: f64,
        by: OpenBy,
        was_seeking: bool,
    ) -> Result<(), Refused> {
        let was_playing = self.is_playing;
        // Read before stop_decode() drops an unanswered reposition, and before the open replaces
        // the counter: a refused rebuild keeps this position and answers its seek with it.
        let heard = self
            .reposition
            .unwrap_or_else(|| self.played_position_secs());
        self.stop_decode();
        // Nothing reads what the old stream may still write to its flag.
        self.cpal_stream_error = None;
        match self.current_buffer.clone() {
            Some(buffer) => self
                .rebuild_pipeline_on_device(buffer, was_playing, was_seeking, position, by)
                .map_err(|kind| {
                    // No decoder is left: the counter is what the next Play rebuilds from.
                    self.set_played_position(heard);
                    Refused {
                        kind,
                        unanswered_seek: (was_seeking && !by.reports_failure()).then_some(heard),
                    }
                }),
            None => Ok(()),
        }
    }

    /// Settle a seek a refused rebuild tore down: the decoder that would have acked it is gone,
    /// and the listener's next Play resumes from what was heard, not from the target.
    fn answer_abandoned_seek(&mut self, heard: Option<f64>) {
        let Some(heard) = heard else {
            return;
        };
        (self.callback)(PlayerEvent::StateChange(
            self.settled_state(),
            self.current_seq,
        ));
        (self.callback)(PlayerEvent::TimeUpdate(heard, self.current_seq));
    }

    /// Rebuild a torn-down pipeline on the selected device at the last-heard position.
    pub(super) fn recover_audio_device(&mut self) {
        self.rebuild_pipeline_at(self.effective_position(), OpenBy::Request);
    }

    /// A loss is told before the list that shows it: from the list alone, TIDAL moves the music to
    /// the default output, playing.
    pub(super) fn handle_devices_changed(&mut self) {
        let devices = self.outputs.list();
        let left = self
            .cpal_stream
            .as_ref()
            .and_then(|open| open.stream.bound_to())
            .is_some_and(|index| !self.outputs.holds(index));
        if left {
            self.report_device_lost();
        } else {
            (self.callback)(PlayerEvent::AudioDevices(devices));
        }
        self.reopen_lost_default_output();
    }

    /// The output died under the stream. A System Default output then reopens unprompted, now
    /// on a default that exists or else on the next one to appear: the SDK's own pick of it is
    /// a no-op, and nobody waits on that answer.
    pub(super) fn handle_device_lost(&mut self) {
        self.report_device_lost();
        self.reopen_lost_default_output();
    }

    /// As the official engine: pause, report the loss once, list the devices again. The dead
    /// stream goes, and a System Default output is armed to reopen.
    fn report_device_lost(&mut self) {
        // Before the pause: a fade the callback finished promotes here, and its `active` would
        // otherwise follow the `paused`.
        self.cancel_crossfade();
        if self.is_playing {
            self.handle_pause();
        }
        (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::Disconnected));
        // A server gone with the stream cannot say its output left, and TIDAL picks again the one
        // it still sees listed.
        if let Some(index) = self
            .cpal_stream
            .as_ref()
            .and_then(|open| open.stream.bound_to())
        {
            self.outputs.forget(index);
        }
        self.handle_get_audio_devices();
        self.cpal_stream = None;
        // A late fault of the old stream would otherwise report twice.
        self.cpal_stream_error = None;
        self.reopen_default_on_arrival = self.output_is_default;
    }

    /// cpal saw the default change to nothing. Asked again here, later than on cpal's thread:
    /// a default there now took the stream, as Windows' own reroute does, and the output moves to
    /// it in case the stream died meanwhile. None left, or one that will not open, is a loss.
    pub(super) fn handle_default_output_gone(&mut self) {
        self.cancel_crossfade();
        if !(self.default_output_present)() {
            self.handle_device_lost();
        } else if self.has_track
            && let Err(refused) = self.rebuild_held_pipeline(
                self.effective_position(),
                OpenBy::AutoReopen,
                self.seeking,
            )
        {
            // The open just failed: the next device event retries, not this same moment.
            self.report_device_lost();
            // After the loss's own pause, whatever that pause announced.
            self.answer_abandoned_seek(refused.unanswered_seek);
        }
    }

    /// Reopen, paused, a System Default output lost with no device left, once a default appears:
    /// the official engine re-inits there unprompted. The loss stays armed until an open works,
    /// since Windows orders neither its events nor the default's readiness.
    pub(super) fn reopen_lost_default_output(&mut self) {
        #[cfg(target_os = "windows")]
        let bypass_busy = self.is_exclusive_mode
            || self.is_asio_mode
            || self.asio_teardown.is_some()
            || self.pending_device_switch.is_some();
        #[cfg(not(target_os = "windows"))]
        let bypass_busy = false;
        let facts = ReopenFacts {
            armed: self.reopen_default_on_arrival,
            stream_open: self.cpal_stream.is_some(),
            output_is_default: self.output_is_default,
            has_track: self.has_track,
            is_playing: self.is_playing,
            load_in_flight: self.loading_gen.is_some(),
            orphaned: self.orphaned,
            bypass_busy,
        };
        if !facts.allow() || !(self.default_output_present)() {
            return;
        }
        self.cancel_crossfade();
        self.rebuild_pipeline_at(self.effective_position(), OpenBy::AutoReopen);
    }

    fn rebuild_pipeline_on_device(
        &mut self,
        buffer: RamBuffer,
        was_playing: bool,
        was_seeking: bool,
        seek_to: f64,
        by: OpenBy,
    ) -> Result<(), DeviceErrorKind> {
        // Track unchanged on a switch/recovery: the format is known. Re-probing
        // here would block the player thread on a mid-stream buffer, which means
        // silence since the pipeline is already torn down. Reuse the format for the
        // cpal open; the decode thread re-probes on its own thread.
        let sr = self.sample_rate;
        let ch = self.channels;

        let device = self.resolve_output_device(by)?;

        let opened = match open_output_stream(&device, sr, ch, &self.output_gain()) {
            Ok(o) => o,
            Err(failure) => {
                let kind = failure.device_error();
                if by.reports_failure() {
                    (self.callback)(PlayerEvent::DeviceError(kind));
                }
                return Err(kind);
            }
        };

        let actual_rate = opened.rate;
        let actual_channels = opened.channels;
        self.cpal_muted = Some(opened.muted);
        self.cpal_mute_ack = Some(opened.mute_ack);
        self.cpal_stream_error = Some(opened.stream_error);
        self.played_samples = opened.played_samples;
        self.cpal_xfade = Some(opened.xfade);
        self.cpal_epoch = Some(std::sync::Arc::clone(&opened.epoch));
        self.xfade_seen_gen = 0;

        self.sample_rate = actual_rate;
        self.channels = actual_channels;
        // Only `output_sample_rate` can go stale here: the file's own `sample_rate` in
        // the stored snapshot is fixed at probe time, but the stream this rebuild just
        // opened may now run at a different rate than when the snapshot was taken.
        if let Some(fmt) = self.last_media_format.as_mut() {
            fmt.output_sample_rate = actual_rate;
        }
        self.decoded_samples.store(0, Relaxed);
        self.played_samples.store(0, Relaxed);

        let (decode_cmd_tx, decode_cmd_rx) = mpsc::channel();
        let (decode_event_tx, decode_event_rx) = mpsc::channel();
        let decoded_samples = self.decoded_samples.clone();

        let decode_buffer = buffer.clone();
        let reader_cancel = Arc::new(AtomicBool::new(false));
        self.decode_reader_cancel = Some(reader_cancel.clone());
        let Some(decode_handle) = spawn_decode_thread(DecodeThreadConfig {
            buffer: decode_buffer,
            producer: opened.producer,
            decoded_samples,
            cmd_rx: decode_cmd_rx,
            event_tx: decode_event_tx,
            output_rate: actual_rate,
            output_channels: actual_channels,
            epoch: opened.epoch,
            reader_cancel,
        }) else {
            // Reported like the open's other failures, unless `by` keeps it silent; nothing is
            // installed, since a pipeline whose decoder does not exist would play nothing.
            let kind = DeviceErrorKind::Unknown;
            if by.reports_failure() {
                (self.callback)(PlayerEvent::DeviceError(kind));
            }
            return Err(kind);
        };

        self.cpal_stream = Some(super::OpenStream {
            stream: opened.stream,
            #[cfg(target_os = "windows")]
            output: self.open_output(&device),
        });
        // An output is open again: the loss that armed a reopen is behind it.
        self.reopen_default_on_arrival = false;
        self.decode_cmd_tx = Some(decode_cmd_tx);
        self.decode_event_rx = Some(decode_event_rx);
        self.decode_handle = Some(decode_handle);
        self.current_buffer = Some(buffer);
        // A released track is held again; a live one already was.
        self.has_track = true;

        #[cfg(target_os = "windows")]
        self.init_volume_sync();

        // A fresh decoder already stands at 0, but an interrupted seek there still needs the ack
        // that settles it.
        if seek_to > 0.0 || was_seeking {
            self.send_reposition(seek_to);
            // Re-arm ONLY when a real transport seek was interrupted: stop_decode() cleared
            // it, and whoever re-issues it owns putting it back. An internal reposition must
            // stay invisible; announced, it settles as Active, and the stall detector emits
            // Idle only on the edge. A buffering track would read as playing until it ends.
            if was_seeking {
                self.seeking = true;
                self.seek_target = Some(seek_to);
                self.seek_wall_start = Some(std::time::Instant::now());
            }
        }

        if was_playing {
            self.start_playback();
        }
        Ok(())
    }

    /// Resolve the configured output device and record its concrete name in `current_output_name`,
    /// which the shared re-assert guard compares against. Every cpal-open path resolves here; the
    /// error is already reported unless `by` keeps it silent; a caller ending the track names it.
    pub(super) fn resolve_output_device(
        &mut self,
        by: OpenBy,
    ) -> Result<super::output::OutputDevice, DeviceErrorKind> {
        // The request's class, found or not: a named pick that found nothing is no default.
        self.output_is_default = self
            .current_device_id
            .as_deref()
            .is_none_or(super::output::is_default_selector);
        match self.outputs.resolve(self.current_device_id.as_deref()) {
            Some(d) => {
                self.current_output_name = super::output::output_device_name(&d);
                Ok(d)
            }
            None => {
                if by.reports_failure() {
                    (self.callback)(PlayerEvent::DeviceError(DeviceErrorKind::NotFound));
                }
                Err(DeviceErrorKind::NotFound)
            }
        }
    }

    pub(super) fn handle_get_audio_devices(&mut self) {
        let devices = self.outputs.list();
        (self.callback)(PlayerEvent::AudioDevices(devices));
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/thread/device.rs"]
mod tests;
