mod loss;
#[cfg(any(not(target_os = "macos"), test))]
mod rearm;
mod rebuild;
#[cfg(not(target_os = "macos"))]
mod switch;

#[cfg(not(target_os = "macos"))]
pub(super) use rearm::{Held, SwitchRearm};
pub(super) use rebuild::OpenBy;

use super::PlayerThread;
#[cfg(not(target_os = "macos"))]
use super::bypass::Bypass;
#[cfg(target_os = "macos")]
use crate::player::DeviceErrorKind;
use crate::player::{OutputMode, PlayerEvent};

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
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
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/device.rs"]
mod tests;
