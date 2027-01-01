use super::{Bypass, BypassStart};
use crate::player::buffer::RamBuffer;
use crate::player::exclusive::ExclusiveCommand;
use crate::player::seek_request::SeekRequest;
use crate::player::thread::PlayerThread;
use crate::player::{PlaybackState, PlayerEvent};

/// What the player tells the stream a bypass backend holds.
#[derive(Clone, Copy)]
pub(super) enum Transport {
    Play,
    Pause,
}

impl Transport {
    fn label(self) -> &'static str {
        match self {
            Self::Play => "play",
            Self::Pause => "pause",
        }
    }
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// Starts `buffer` on the bypass output in use, at the queued seek or else at the load's
    /// resume position.
    pub(in crate::player::thread) fn start_bypass(
        &mut self,
        buffer: RamBuffer,
        start_paused: bool,
    ) -> BypassStart {
        let Some(via) = self.engaged() else {
            return BypassStart::NotEngaged;
        };
        let ready = match via {
            Bypass::Exclusive => self.ensure_exclusive_handle(),
            Bypass::Asio => self.ensure_asio_handle(),
        };
        if !ready {
            return BypassStart::NotEngaged;
        }
        let seek_to = self.take_start_position();
        if self.spawn_bypass_decoder(via, buffer, seek_to, start_paused) {
            BypassStart::Started
        } else {
            BypassStart::Refused
        }
    }

    /// `false`: the track is already ended (no handle, or the OS refused the thread).
    pub(in crate::player::thread) fn spawn_bypass_decoder(
        &mut self,
        via: Bypass,
        buffer: RamBuffer,
        seek_to: Option<f64>,
        start_paused: bool,
    ) -> bool {
        match via {
            Bypass::Exclusive => self.spawn_exclusive_decoder(buffer, seek_to, start_paused),
            Bypass::Asio => self.spawn_asio_decoder(buffer, seek_to, start_paused),
        }
    }

    /// Stream-scoped: with no live id there is nothing to act on, and a made-up one would match no
    /// stream. `false`: no backend is held.
    pub(super) fn send_transport(&self, via: Bypass, what: Transport) -> bool {
        if !self.has_handle(via) {
            return false;
        }
        let Some(stream_id) = self.slot(via).stream_id else {
            crate::vprintln!("{} {}: no live stream id", via.tag(), what.label());
            return true;
        };
        match via {
            Bypass::Exclusive => {
                if let Some(ref handle) = self.exclusive_handle {
                    handle.send(match what {
                        Transport::Play => ExclusiveCommand::Play { stream_id },
                        Transport::Pause => ExclusiveCommand::Pause { stream_id },
                    });
                }
            }
            Bypass::Asio => self.tell_asio(what, stream_id),
        }
        true
    }

    /// Whether the live decoder took the seek. A decoder that died without reporting leaves its
    /// sender in place. Only the result of the send shows it, not the presence of the sender.
    fn dispatch_bypass_seek(&mut self, via: Bypass, secs: f64) -> bool {
        let gen_id = self.next_seek_gen();
        self.slot(via)
            .seek_tx
            .as_ref()
            .is_some_and(|tx| tx.send(SeekRequest { secs, gen_id }).is_ok())
    }

    /// Where playback actually is, for a seek nothing took.
    fn restore_bypass_position(&self, via: Bypass) {
        let live = self.slot(via).last_pos.unwrap_or(0.0);
        (self.callback)(PlayerEvent::TimeUpdate(live, self.current_seq));
    }

    pub(in crate::player::thread) fn play_bypass(&mut self, via: Bypass) {
        // The switch parked behind a draining driver starts the track, at the queued seek.
        let parked = !self.has_handle(via) && self.pending_device_switch.is_some();
        if !parked && let Some(seek_time) = self.take_start_position() {
            // Announce the position something actually took, as `seek_bypass` does: a queued
            // seek can outlive its decoder, and a park leaves none at all.
            let target = seek_time.max(0.0);
            if self.dispatch_bypass_seek(via, seek_time) {
                self.slot_mut(via).last_pos = Some(target);
                (self.callback)(PlayerEvent::TimeUpdate(target, self.current_seq));
            } else if self.has_handle(via)
                && let Some(buffer) = self.current_buffer.clone()
            {
                // A respawn carries the position, making the announced target reachable.
                if !self.spawn_bypass_decoder(via, buffer, Some(seek_time), false) {
                    // Refused: the track is ended, and this Play with it.
                    return;
                }
                (self.callback)(PlayerEvent::TimeUpdate(target, self.current_seq));
            } else {
                // Nothing took it: no handle to respawn a decoder on, or no buffer.
                self.restore_bypass_position(via);
                crate::vprintln!(
                    "[PLAY]   {}: no decoder took the queued seek; position restored",
                    via.name()
                );
            }
        } else if !self.send_transport(via, Transport::Play) && via == Bypass::Asio {
            // Still in ASIO mode with the handle gone: a device switch parked behind the driver
            // teardown owns the next one, and reads this Play back from `is_playing`. Loud: until
            // that reap lands the transport reports Active with nothing feeding it.
            crate::verr!("[ASIO]   play: handle released, waiting on the parked switch");
        }
        self.is_playing = true;
        self.governor.buffer_progress().set_playback_active(true);
    }

    /// `announce` as in `pause_transport`.
    pub(in crate::player::thread) fn pause_bypass(&mut self, via: Bypass, announce: bool) {
        let told = self.send_transport(via, Transport::Pause);
        if announce && self.is_playing && !(told && self.backend_live) {
            // A draining driver, or a device that then refuses to open, never reports this pause.
            (self.callback)(PlayerEvent::StateChange(
                PlaybackState::Paused,
                self.current_seq,
            ));
        }
        self.is_playing = false;
        self.governor.buffer_progress().set_playback_active(false);
        self.resume_store.flush_if_due(true);
    }

    /// Seeks in place: the decoder moves, then has its backend flush what it buffered.
    pub(in crate::player::thread) fn seek_bypass(&mut self, via: Bypass, secs: f64) {
        if !self.has_track {
            // No live decoder yet: queue as a user seek override, which supersedes any
            // auto-resume the upcoming load resolves. Untagged, the queue keeps nothing: the
            // target the UI already took would stand.
            if !self.queue_user_seek(secs) {
                self.restore_bypass_position(via);
            }
            return;
        }
        // Dispatch first: announcing before a successful send would pin the UI on a target the
        // decoder never received.
        if !self.dispatch_bypass_seek(via, secs) {
            // The switch parked behind the draining driver starts the track again, at `secs`.
            if self.pending_device_switch.is_some() && self.queue_user_seek(secs) {
                return;
            }
            self.restore_bypass_position(via);
            crate::vprintln!(
                "[SEEK]   {}: no live decoder; position restored",
                via.name()
            );
            return;
        }
        let target = secs.max(0.0);
        // A return to shared before the first report past the seek resumes from this target.
        self.slot_mut(via).last_pos = Some(target);
        // Pin the UI to the target: until the flush lands the backend still reports the pre-seek
        // position, which would walk the bar back. Cleared by the matching SeekSettled.
        self.seeking = true;
        self.seek_target = Some(target);
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Seeking,
            self.current_seq,
        ));
        (self.callback)(PlayerEvent::TimeUpdate(target, self.current_seq));
    }

    /// Hands the device back now. The decoder is retired first: left waiting on a released device,
    /// it would leak with its thread and full-track buffer.
    pub(in crate::player::thread) fn free_bypass(&mut self, via: Bypass) {
        self.retire_bypass_reader(via);
        match via {
            Bypass::Asio => {
                if let Some(handle) = self.asio_handle.take() {
                    self.asio_teardown = handle.shutdown();
                }
            }
            // The render outlives the release: with its decoder retired, a late StartStream is
            // refused at dequeue, and with no id its late reports name no one.
            Bypass::Exclusive => {
                if let Some(ref handle) = self.exclusive_handle {
                    handle.send(ExclusiveCommand::ReleaseDevice);
                }
                self.exclusive.stream_id = None;
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass/transport.rs"]
mod tests;
