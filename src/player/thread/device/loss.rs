//! An output that goes away under the track, and the default that comes back.

use super::rebuild::OpenBy;
use crate::player::thread::PlayerThread;
use crate::player::{DeviceErrorKind, PlayerEvent};

/// What decides whether a default that appeared reopens a System Default output lost with no
/// device left; named fields keep two of them from trading places unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ReopenFacts {
    /// The loss that left no device armed the reopen, and nothing took it since.
    armed: bool,
    stream_open: bool,
    output_is_default: bool,
    has_track: bool,
    /// A Play opens its output itself.
    is_playing: bool,
    /// A load opens its own stream.
    load_in_flight: bool,
    orphaned: bool,
    /// Exclusive or ASIO holds the output, or a switch is parked behind a teardown.
    bypass_busy: bool,
}

impl ReopenFacts {
    fn allow(self) -> bool {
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

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// Rebuild a torn-down pipeline on the selected device at the last-heard position.
    pub(in crate::player::thread) fn recover_audio_device(&mut self) {
        // The ring of a paused fade goes with a stream found dead.
        self.cancel_crossfade();
        self.rebuild_pipeline_at(self.effective_position(), OpenBy::Held);
    }

    /// A loss is told before the list that shows it: from the list alone, TIDAL moves the music to
    /// the default output, playing.
    pub(in crate::player::thread) fn handle_devices_changed(&mut self) {
        let devices = self.outputs_after_a_loss();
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
    pub(in crate::player::thread) fn handle_device_lost(&mut self) {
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
        (self.callback)(PlayerEvent::AudioDevices(self.outputs.list()));
        self.cpal_stream = None;
        // A late fault of the old stream would otherwise report twice.
        self.cpal_stream_error = None;
        self.reopen_default_on_arrival = self.output_is_default;
    }

    /// cpal saw the default change to nothing. Asked again here, later than on cpal's thread:
    /// a default there now took the stream, as Windows' own reroute does, and the output moves to
    /// it in case the stream died meanwhile. None left, or one that will not open, is a loss.
    pub(in crate::player::thread) fn handle_default_output_gone(&mut self) {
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
    pub(in crate::player::thread) fn reopen_lost_default_output(&mut self) {
        #[cfg(not(target_os = "macos"))]
        let bypass_busy = self.is_exclusive_mode
            || self.is_asio_mode
            || self.asio_teardown.is_some()
            || self.pending_device_switch.is_some();
        #[cfg(target_os = "macos")]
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

    /// The outputs to show, once the loss of exclusive's card is told. The card is checked after
    /// listing, which waits on a server: a card that goes meanwhile is still on that list.
    fn outputs_after_a_loss(&mut self) -> Vec<crate::player::AudioDevice> {
        let devices = self.outputs.list();
        #[cfg(target_os = "linux")]
        if self.lose_unplugged_card() {
            return self.outputs.list();
        }
        devices
    }

    pub(in crate::player::thread) fn handle_get_audio_devices(&mut self) {
        let devices = self.outputs_after_a_loss();
        (self.callback)(PlayerEvent::AudioDevices(devices));
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/device/loss.rs"]
mod tests;
