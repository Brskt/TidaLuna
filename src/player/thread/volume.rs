use super::PlayerThread;
#[cfg(target_os = "windows")]
use crate::platform::volume_sync::{OpenOutput, SessionState, VolumeSync};
use crate::player::PlayerEvent;
#[cfg(target_os = "windows")]
use crate::player::volume::SyncedOutputs;
use std::sync::atomic::Ordering::Relaxed;
#[cfg(target_os = "windows")]
use std::sync::mpsc;

/// A session level this close to the app's is the one it already plays: f32 rounding, no move.
#[cfg(target_os = "windows")]
const SAME_LEVEL: f32 = 1e-4;

/// Put the session at `level`, and record what it then holds: a write can fail before the level
/// went in, or after. An output the sync never wrote to keeps the listener's own, unrecorded.
#[cfg(target_os = "windows")]
fn write_session(
    outputs: &mut SyncedOutputs,
    vs: &VolumeSync,
    level: f32,
) -> windows::core::Result<()> {
    let written = vs.set(level);
    if let Ok(state) = vs.state()
        && ((state.level - level).abs() < SAME_LEVEL || outputs.holds(vs.endpoint()))
    {
        outputs.left(vs.endpoint(), state.level);
    }
    written
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(super) fn handle_set_volume(&mut self, vol: crate::player::Volume) {
        let vol_f32 = vol.as_gain();
        // The session takes this level, over any mixer move queued before it.
        #[cfg(target_os = "windows")]
        {
            if let Some(ref rx) = self.volume_rx {
                rx.try_iter().for_each(drop);
            }
            // Never through a binding the stream left: Windows answers that call by copying the
            // old level onto the new session and reporting it as a mixer move.
            self.rebind_stale_session();
            self.own_level(vol_f32);
        }
        // Exclusive and ASIO bypass the OS session mixer; drive the shared digital
        // gain (the ASIO control thread reads the same cell as the exclusive render).
        #[cfg(not(target_os = "macos"))]
        if self.is_exclusive_mode || self.is_asio_mode {
            self.exclusive_gain.store(f32::to_bits(vol_f32), Relaxed);
        }
        #[cfg(target_os = "windows")]
        if let Some(ref vs) = self.volume_sync {
            match write_session(&mut self.synced_outputs, vs, vol_f32) {
                Ok(()) => {
                    self.volume.store(f32::to_bits(1.0), Relaxed);
                    return;
                }
                Err(e) => crate::vprintln!(
                    "[VOLUME] Session set failed: {e}, falling back to software gain"
                ),
            }
            self.drop_volume_sync();
            return;
        }
        self.volume.store(f32::to_bits(vol_f32), Relaxed);
    }

    /// The app's level from here on: (re-)inits assert it rather than adopt the session's.
    #[cfg(target_os = "windows")]
    fn own_level(&mut self, gain: f32) {
        self.last_volume.store(f32::to_bits(gain), Relaxed);
        self.volume_baseline_established = true;
    }

    /// What a stream opened on `device` plays on: the class of the request the open resolved, or
    /// the device's endpoint id. A default stream's id is a snapshot of the default Windows then
    /// moves it away from, so it is never recorded.
    #[cfg(target_os = "windows")]
    pub(super) fn open_output(&self, device: &super::output::OutputDevice) -> Option<OpenOutput> {
        use cpal::traits::DeviceTrait;
        if self.output_is_default {
            return Some(OpenOutput::SystemDefault);
        }
        let super::output::OutputDevice::Cpal(device) = device;
        device.id().ok().map(|id| OpenOutput::Endpoint(id.1))
    }

    /// The bound session is no longer where the open stream plays: another device, or a default
    /// Windows moved. A call on it then copies its level onto the stream's new session.
    #[cfg(target_os = "windows")]
    fn session_is_stale(&self) -> bool {
        let Some(vs) = self.volume_sync.as_ref() else {
            return false;
        };
        self.cpal_stream
            .as_ref()
            .and_then(|open| open.output.as_ref())
            .and_then(OpenOutput::endpoint)
            .is_some_and(|now| now != vs.endpoint())
    }

    /// A Windows mixer move on the app's session is the user's own: it becomes the app's level.
    #[cfg(target_os = "windows")]
    pub(super) fn drain_session_events(&mut self) {
        if let Some(event) = self.take_session_event() {
            let stale = self.session_is_stale();
            self.record_session_level(event, stale);
        }
    }

    /// Each event carries the session's whole state, level and mute: the last one says it all.
    #[cfg(target_os = "windows")]
    fn take_session_event(&self) -> Option<SessionState> {
        self.volume_rx.as_ref()?.try_iter().last()
    }

    /// The state is read live, which no queued event can outdate; a stale binding is not read and
    /// its last event says the state. A failed read records nothing: an event can be Windows
    /// restating the state after a reroute. A mute is a move to 0, the level kept to unmute to.
    #[cfg(target_os = "windows")]
    fn record_session_level(&mut self, event: SessionState, stale: bool) {
        let state = if stale {
            Some(event)
        } else {
            self.volume_sync.as_ref().and_then(|vs| vs.state().ok())
        };
        let Some(state) = state else {
            return;
        };
        if let Some(ref vs) = self.volume_sync {
            self.synced_outputs.left(vs.endpoint(), state.level);
        }
        let effective = state.effective();
        if (effective - f32::from_bits(self.last_volume.load(Relaxed))).abs() < SAME_LEVEL {
            return;
        }
        self.own_level(effective);
        self.report_session(state);
    }

    #[cfg(target_os = "windows")]
    fn report_session(&self, state: SessionState) {
        (self.callback)(PlayerEvent::VolumeSync {
            level: (state.level * 100.0) as f64,
            muted: state.muted,
        });
    }

    /// Bind the session of the stream that plays now. A binding left behind is never called: its
    /// pending moves are taken from their events, and it is dropped after the new session holds
    /// the app's level.
    #[cfg(target_os = "windows")]
    pub(super) fn init_volume_sync(&mut self) {
        if self.com_guard.is_none() {
            return;
        }
        if !self.volume_sync_enabled {
            self.release_left_session();
            return;
        }
        let stale = self.session_is_stale();
        if let Some(event) = self.take_session_event() {
            self.record_session_level(event, stale);
        }
        let Some(output) = self
            .cpal_stream
            .as_ref()
            .and_then(|open| open.output.clone())
        else {
            crate::vprintln!("[VOLUME] Output endpoint unknown, using software gain");
            self.drop_volume_sync();
            return;
        };

        let (tx, rx) = mpsc::channel();
        let vs = match VolumeSync::new(&output, tx) {
            Ok(vs) => vs,
            Err(e) => {
                // A binding still on the stream's session keeps it; one left behind goes.
                if stale {
                    self.drop_volume_sync();
                }
                crate::vprintln!("[VOLUME] VolumeSync init failed: {e}, using software gain");
                return;
            }
        };
        if self.volume_baseline_established {
            // The app's level goes to the new session: the level Windows keeps per endpoint
            // never wins. A never-set session reports 1.0.
            let app_vol = f32::from_bits(self.last_volume.load(Relaxed));
            if let Err(e) = write_session(&mut self.synced_outputs, &vs, app_vol) {
                // A session at an unknown level: software gain at the app's level.
                self.drop_volume_sync();
                crate::vprintln!("[VOLUME] Session re-assert failed: {e}; using software gain");
                return;
            }
            self.volume.store(f32::to_bits(1.0), Relaxed);
            crate::vprintln!(
                "[VOLUME] Session sync re-asserted at {:.0}%",
                app_vol * 100.0
            );
        } else {
            // Cold start, no level anywhere: the session's persisted level and mute become the
            // app's; a session the user left muted stays silent.
            match vs.state() {
                Ok(initial) => {
                    self.synced_outputs.left(vs.endpoint(), initial.level);
                    self.own_level(initial.effective());
                    self.report_session(initial);
                    self.volume.store(f32::to_bits(1.0), Relaxed);
                    crate::vprintln!(
                        "[VOLUME] Session sync active, initial level: {:.0}%{}",
                        initial.level * 100.0,
                        if initial.muted { " (muted)" } else { "" }
                    );
                }
                Err(e) => {
                    crate::vprintln!("[VOLUME] Initial get failed: {e}, disabling OS volume sync");
                    return;
                }
            }
        }
        self.volume_sync = Some(vs);
        self.volume_rx = Some(rx);
    }

    /// Rebind when the open stream left the bound session: until then a stream Windows rerouted
    /// plays at the level Windows keeps for the new endpoint, not the app's.
    #[cfg(target_os = "windows")]
    pub(super) fn rebind_stale_session(&mut self) {
        if self.session_is_stale() {
            self.init_volume_sync();
        }
    }

    /// Leave session sync for software gain at the app's level; the next load binds again.
    #[cfg(target_os = "windows")]
    pub(super) fn drop_volume_sync(&mut self) {
        self.volume_sync = None;
        self.volume_rx = None;
        let app_vol = self.last_volume.load(Relaxed);
        self.volume.store(app_vol, Relaxed);
    }

    /// With the sync off, lift the level it left on the output of the open stream, unless the
    /// listener moved it since; a mute is always theirs.
    #[cfg(target_os = "windows")]
    pub(super) fn release_left_session(&mut self) {
        if self.volume_sync_enabled {
            return;
        }
        let Some(output) = self
            .cpal_stream
            .as_ref()
            .and_then(|open| open.output.as_ref())
        else {
            return;
        };
        if !output
            .endpoint()
            .is_some_and(|endpoint| self.synced_outputs.holds(&endpoint))
        {
            return;
        }
        let (tx, _rx) = mpsc::channel();
        let released = VolumeSync::new(output, tx).and_then(|vs| {
            let found = vs.state()?.level;
            self.synced_outputs
                .take_back(vs.endpoint(), found, || vs.lift())
        });
        if let Err(e) = released {
            crate::vprintln!("[VOLUME] The level the sync left stays: {e}");
        }
    }

    #[cfg(target_os = "windows")]
    pub(super) fn handle_set_volume_sync(&mut self, enabled: bool) {
        if !enabled {
            // While still enabled, which init needs: the calls below must not reach a binding
            // the stream left.
            self.rebind_stale_session();
        }
        self.volume_sync_enabled = enabled;
        if enabled {
            // A shared stream binds now; without one, the next load does.
            if self.cpal_stream.is_some() {
                self.init_volume_sync();
            }
            return;
        }
        // The mixer's last move is the level software gain takes over.
        self.drain_session_events();
        let Some(ref vs) = self.volume_sync else {
            self.release_left_session();
            return;
        };
        let level = f32::from_bits(self.last_volume.load(Relaxed));
        // Mute cpal across the handover from the session level to software gain, and unmute only
        // after one silent callback (via mute_ack).
        if let Some(ref muted) = self.cpal_muted {
            muted.store(true, Relaxed);
        }
        self.volume.store(f32::to_bits(level), Relaxed);
        if let Err(e) = vs.set(1.0) {
            // The level may be at 1.0 already, with only the unmute failed: back to the app's.
            let _ = write_session(&mut self.synced_outputs, vs, level);
            self.volume.store(f32::to_bits(1.0), Relaxed);
            // A seek in flight holds the same mute and lifts it with its answer.
            if !self.seeking
                && let Some(ref muted) = self.cpal_muted
            {
                muted.store(false, Relaxed);
            }
            crate::vprintln!("[VOLUME] Cannot disable sync: set(1.0) failed: {e}");
            self.volume_sync_enabled = true;
            return;
        }
        self.synced_outputs.forget(vs.endpoint());
        if let Some(ref ack) = self.cpal_mute_ack {
            ack.store(false, Relaxed);
        }
        self.pending_unmute = true;
        self.volume_sync = None;
        self.volume_rx = None;
        crate::vprintln!(
            "[VOLUME] Session sync disabled, transferred {:.0}% to software gain",
            level * 100.0
        );
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/thread/volume.rs"]
mod tests;
