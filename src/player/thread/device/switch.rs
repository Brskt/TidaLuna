//! The switches to exclusive mode and ASIO, and back to shared output.

use super::rearm::SwitchRearm;
#[cfg(target_os = "linux")]
use crate::player::alsa::AlsaDevice as SystemDevice;
use crate::player::asio::host::AsioHandle;
use crate::player::exclusive::ExclusiveHandle;
use crate::player::thread::PlayerThread;
use crate::player::thread::bypass::Bypass;
#[cfg(target_os = "windows")]
use crate::player::wasapi::WasapiDevice as SystemDevice;
use crate::player::{DeviceErrorKind, OutputMode, PlayerEvent};
use std::sync::atomic::Ordering::Relaxed;

/// What a switch to a bypass output cuts, for the track to come back as it was.
struct Interrupted {
    position: Option<f64>,
    was_playing: bool,
    was_seeking: bool,
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// A switch whose backend thread the OS refused: the track comes back in shared output with
    /// both bypass flags down (one left up with no handle would route Play and the poll nowhere).
    /// Not via `rearm_shared`: it reads the position in the slot of `via`, which never opened here.
    fn rearm_shared_after_refused_backend(&mut self, via: Bypass, cut: Interrupted) {
        let backend = via.tag();
        self.is_asio_mode = false;
        self.is_exclusive_mode = false;
        match self.switch_rearm(crate::player::thread::retained_track()) {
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

    /// Takes the current output down for a bypass one, and returns what that cuts.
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
    pub(super) fn switch_to_asio(&mut self, id: String) {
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

    pub(super) fn switch_to_exclusive(&mut self, id: String) {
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
    pub(in crate::player::thread) fn spawn_exclusive(&mut self, id: &str) -> bool {
        self.exclusive_handle = ExclusiveHandle::spawn::<SystemDevice>(
            id.to_string(),
            self.exclusive_gain.clone(),
            self.normalization.clone(),
        );
        self.is_exclusive_mode = self.exclusive_handle.is_some();
        self.is_exclusive_mode
    }

    /// Before a load starts: the output that refused the track before this one is asked again.
    pub(in crate::player::thread) fn retake_output(&mut self) {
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

        match self.switch_rearm(crate::player::thread::retained_track()) {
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

    pub(in crate::player::thread) fn bypass_to_shared(&mut self, via: Bypass, id: String) {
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
        match self.switch_rearm(crate::player::thread::retained_track()) {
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
