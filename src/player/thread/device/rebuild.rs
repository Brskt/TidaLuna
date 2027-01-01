//! Opening the shared output for the track held, on the device picked.

use crate::player::buffer::RamBuffer;
use crate::player::thread::PlayerThread;
use crate::player::thread::decode::{DecodeThreadConfig, spawn_decode_thread};
use crate::player::thread::output::open_output_stream;
use crate::player::{DeviceErrorKind, PlayerEvent};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;

/// Who asked for an output to open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player::thread) enum OpenBy {
    /// A load, whose failure ends the track.
    Load,
    /// The held track, playing.
    Held,
    /// The held track, paused. TIDAL picks an output by itself when a device leaves the list, with
    /// maybe none left, and answers an error with a STOP that loses the place.
    PausedPick,
    /// `reopen_lost_default_output`, on a device event nobody asked about.
    AutoReopen,
}

impl OpenBy {
    /// A pick is heard at once only when something plays.
    pub(super) fn pick(is_playing: bool) -> Self {
        if is_playing {
            Self::Held
        } else {
            Self::PausedPick
        }
    }

    /// What a failed open tells the listener. `None`: the next Play retries, or for an automatic
    /// reopen the next device event.
    fn told(self, failure: DeviceErrorKind) -> Option<DeviceErrorKind> {
        match (self, failure) {
            (Self::PausedPick | Self::AutoReopen, _) => None,
            // TIDAL answers a loss by keeping the track in its place, and `NotFound` with a STOP.
            (Self::Held, DeviceErrorKind::NotFound) => Some(DeviceErrorKind::Disconnected),
            (Self::Load | Self::Held, _) => Some(failure),
        }
    }
}

/// A rebuild whose open failed after its teardown had already run.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Refused {
    /// The failure itself. `OpenBy::told` decides what the page has heard of it, if anything.
    pub(super) kind: DeviceErrorKind,
    /// The position heard before the teardown cleared a seek in flight, when no reported error
    /// answers that seek: TIDAL meets any but a loss with a STOP, which settles it.
    pub(super) unanswered_seek: Option<f64>,
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// Tear down the cpal stream and rebuild the pipeline on the resolved device at
    /// `position`, preserving play state. No-op when no track is loaded. Shared by
    /// manual device switching and device-loss recovery. A refused rebuild leaves the track
    /// held: the listener's next Play rebuilds again (`recover_audio_device`).
    pub(super) fn rebuild_pipeline_at(&mut self, position: f64, by: OpenBy) {
        if !self.has_track {
            return;
        }
        if let Err(refused) = self.rebuild_held_pipeline(position, by, self.seeking) {
            crate::vprintln!(
                "[AUDIO] rebuild refused ({}); Play retries",
                refused.kind.as_str()
            );
            if self.is_playing {
                self.handle_pause();
            }
            self.answer_abandoned_seek(refused.unanswered_seek);
        }
    }

    /// Rebuild the held buffer's pipeline at `position`. `was_seeking` is read before any
    /// teardown, like `was_playing`: only a rebuild that interrupted a real transport seek may
    /// re-announce one.
    pub(super) fn rebuild_held_pipeline(
        &mut self,
        position: f64,
        by: OpenBy,
        was_seeking: bool,
    ) -> Result<(), Refused> {
        let was_playing = self.is_playing;
        let position = self.reopen_position(position);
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
                        unanswered_seek: (was_seeking
                            && matches!(by.told(kind), None | Some(DeviceErrorKind::Disconnected)))
                        .then_some(heard),
                    }
                }),
            None => Ok(()),
        }
    }

    /// Settle a seek a refused rebuild tore down: the decoder that would have acked it is gone,
    /// and the listener's next Play resumes from what was heard, not from the target.
    pub(super) fn answer_abandoned_seek(&mut self, heard: Option<f64>) {
        let Some(heard) = heard else {
            return;
        };
        (self.callback)(PlayerEvent::StateChange(
            self.settled_state(),
            self.current_seq,
        ));
        (self.callback)(PlayerEvent::TimeUpdate(heard, self.current_seq));
    }

    fn rebuild_pipeline_on_device(
        &mut self,
        buffer: RamBuffer,
        was_playing: bool,
        was_seeking: bool,
        seek_to: f64,
        by: OpenBy,
    ) -> Result<(), DeviceErrorKind> {
        // The track's own format, whichever output read its header: the last shared stream may
        // have played another one. Not probed here, which would block the player thread on a
        // mid-stream buffer.
        let (sr, ch) = match buffer.header() {
            Some(header) => (header.sample_rate, header.channels),
            None => (self.sample_rate, self.channels),
        };

        let device = self.resolve_output_device(by)?;

        let opened = match open_output_stream(&device, sr, ch, &self.output_gain()) {
            Ok(o) => o,
            Err(failure) => {
                let kind = failure.device_error();
                if let Some(told) = by.told(kind) {
                    (self.callback)(PlayerEvent::DeviceError(told));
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
            if let Some(told) = by.told(kind) {
                (self.callback)(PlayerEvent::DeviceError(told));
            }
            return Err(kind);
        };

        self.cpal_stream = Some(crate::player::thread::OpenStream {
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
    pub(in crate::player::thread) fn resolve_output_device(
        &mut self,
        by: OpenBy,
    ) -> Result<crate::player::thread::output::OutputDevice, DeviceErrorKind> {
        // The request's class, found or not: a named pick that found nothing is no default.
        self.output_is_default = self
            .current_device_id
            .as_deref()
            .is_none_or(crate::player::thread::output::is_default_selector);
        match self.outputs.resolve(self.current_device_id.as_deref()) {
            Some(d) => {
                self.current_output_name = crate::player::thread::output::output_device_name(&d);
                Ok(d)
            }
            None => {
                if let Some(told) = by.told(DeviceErrorKind::NotFound) {
                    (self.callback)(PlayerEvent::DeviceError(told));
                }
                Err(DeviceErrorKind::NotFound)
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/device/rebuild.rs"]
mod tests;
