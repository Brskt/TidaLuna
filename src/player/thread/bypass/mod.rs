use super::PlayerThread;
use super::load::resolve_start_position;
use crate::player::packet_failure::PacketFailure;
use crate::player::seek_request::SeekRequest;
use crate::player::{
    DeviceErrorKind, MediaErrorCode, OutputMode, PlaybackState, PlayerEvent, ResumePolicy,
};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use transport::Transport;

#[cfg_attr(target_os = "linux", path = "no_asio.rs")]
mod asio;
mod events;
mod exclusive;
mod transport;

/// An output that bypasses the OS mixer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Bypass {
    Exclusive,
    Asio,
}

impl Bypass {
    pub(super) fn of(mode: OutputMode) -> Option<Self> {
        match mode {
            OutputMode::Exclusive => Some(Self::Exclusive),
            OutputMode::Asio => Some(Self::Asio),
            OutputMode::Shared => None,
        }
    }

    /// The log prefix of its backend.
    pub(super) fn tag(self) -> &'static str {
        match self {
            Self::Exclusive => crate::player::exclusive::TAG,
            Self::Asio => "[ASIO]",
        }
    }

    pub(super) fn name(self) -> &'static str {
        match self {
            Self::Exclusive => "exclusive",
            Self::Asio => "ASIO",
        }
    }
}

/// What the player thread keeps about one bypass output, whatever its backend.
#[derive(Default)]
pub(super) struct BypassSlot {
    /// Retires the live decoder's reader.
    pub(super) cancel: Option<Arc<AtomicBool>>,
    /// To the live decoder, for in-place seeks (no respawn).
    pub(super) seek_tx: Option<mpsc::Sender<SeekRequest>>,
    /// Scopes Play/Pause to the adopted stream, and gates the events of a superseded one: they
    /// cannot null a newer track's `has_track`.
    pub(super) stream_id: Option<u32>,
    /// Live position (floor-free, this session): restores it on a switch to shared, where
    /// resume_store's 1s floor and cross-session persistence would lose it or go stale.
    pub(super) last_pos: Option<f64>,
    /// Where an ASIO stream was asked to open, until its decoder lands there: the driver reports
    /// 0:00 meanwhile.
    pub(super) opening_at: Option<f64>,
    /// Debounced device release, armed on an idle held device. Cleared on resume, load and
    /// re-engage: a short pause or a track-change stop->load never releases.
    pub(super) release_at: Option<Instant>,
    /// The canonical id of a track the device in use cannot play here (rate or format). Its shared
    /// re-arm must not engage the output again (loop); other tracks keep using it. Cleared when a
    /// different track loads, the device changes or the output engages again.
    pub(super) skip_track: Option<String>,
}

impl BypassSlot {
    /// Retires the outgoing decoder and drops its position. A same-track load keeps the skip: the
    /// unsupported track stays shared instead of re-engaging.
    pub(super) fn reset_for_load(&mut self, track_id: &str) {
        if let Some(cancel) = self.cancel.take() {
            cancel.store(true, Relaxed);
        }
        self.seek_tx = None;
        self.last_pos = None;
        self.skip_track.take_if(|skipped| skipped != track_id);
        // A new load means the prior stop was a track change, not a real stop: the device is
        // never freed mid-change.
        self.release_at = None;
    }
}

/// What a load's try at a bypass backend came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum BypassStart {
    /// Not the backend in use: the load goes on down the other paths.
    NotEngaged,
    /// A decoder streams the track.
    Started,
    /// The OS refused the decoder thread, and the track is already ended: the load stops here.
    Refused,
}

/// How long a bypass device is held with nothing playing before other apps get it back. A resume
/// or a next track within it keeps the device (instant, no DAC pop); a later ASIO one respawns
/// the driver.
const BYPASS_IDLE_RELEASE: Duration = Duration::from_secs(10);

/// How long a start waits on a draining ASIO teardown before leaving it to drain.
pub(super) const ASIO_DRAIN_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

/// Does a seek queued while no bypass decoder was live still apply to the track a load is
/// about to open? Its tag is the only thing that can answer. A restart and a cast answer no
/// whatever the tag holds: each names its own position.
pub(super) fn queued_seek_survives(
    queued_track: Option<&str>,
    track_id: &str,
    resume_policy: ResumePolicy,
) -> bool {
    match queued_track {
        Some(tagged) => {
            tagged == track_id
                && !matches!(resume_policy, ResumePolicy::Restart | ResumePolicy::Cast(_))
        }
        None => false,
    }
}

/// Whether a backend's settlement answers the seek the player is actually waiting on.
/// `stream_id` alone only proves the decoder was not replaced; two seeks issued on one
/// live stream share it, leaving the older answer free to settle the newer. Pure, to be
/// unit-tested without a backend.
fn seek_ack_is_current(
    current_stream_id: Option<u32>,
    current_gen: u32,
    ack_stream_id: u32,
    ack_gen: u32,
) -> bool {
    current_stream_id == Some(ack_stream_id) && current_gen == ack_gen
}

/// Whether a per-track device verdict may be charged to the track now playing. Two ids match
/// or nothing does: a refusal can take seconds, and a superseded stream's would otherwise mark
/// whatever track loaded while it negotiated. Pure, to be unit-tested without a backend.
fn verdict_names_current_stream(current: Option<u32>, verdict: Option<u32>) -> bool {
    matches!((current, verdict), (Some(a), Some(b)) if a == b)
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// The bypass output in use, `None` in shared.
    pub(super) fn engaged(&self) -> Option<Bypass> {
        if self.is_asio_mode {
            Some(Bypass::Asio)
        } else if self.is_exclusive_mode {
            Some(Bypass::Exclusive)
        } else {
            None
        }
    }

    pub(super) fn slot(&self, via: Bypass) -> &BypassSlot {
        match via {
            Bypass::Exclusive => &self.exclusive,
            Bypass::Asio => &self.asio,
        }
    }

    pub(super) fn slot_mut(&mut self, via: Bypass) -> &mut BypassSlot {
        match via {
            Bypass::Exclusive => &mut self.exclusive,
            Bypass::Asio => &mut self.asio,
        }
    }

    /// Whether the backend is about to send an event that should not wait for the idle poll: the
    /// length of the track it opens (the SDK needs it before it plays), its answer to a play or a
    /// pause, or the track's end.
    pub(super) fn awaits_bypass_event(&self) -> bool {
        /// Longer than the wait between two position reports of a backend.
        const END_WATCH: f64 = 1.0;
        let Some(via) = self.engaged().filter(|_| self.has_track) else {
            return false;
        };
        let near_the_end = || {
            self.current_duration > 0.0
                && self
                    .slot(via)
                    .last_pos
                    .is_some_and(|at| self.current_duration - at < END_WATCH)
        };
        !self.duration_announced
            || self.is_playing != self.backend_live
            || self.is_playing && near_the_end()
    }

    fn has_handle(&self, via: Bypass) -> bool {
        match via {
            Bypass::Exclusive => self.exclusive_handle.is_some(),
            Bypass::Asio => self.asio_handle.is_some(),
        }
    }

    /// Wakes the retired reader to quiesce instead of parking on the read timeout. Dropping
    /// `seek_tx` ends a decoder parked at EOF.
    pub(super) fn retire_bypass_reader(&mut self, via: Bypass) {
        // Matched here and not through `slot_mut`: the buffer is borrowed beside the slot.
        let slot = match via {
            Bypass::Exclusive => &mut self.exclusive,
            Bypass::Asio => &mut self.asio,
        };
        slot.seek_tx = None;
        super::retire_reader(&mut slot.cancel, self.current_buffer.as_ref());
    }

    fn arm_bypass_release(&mut self, via: Bypass) {
        self.slot_mut(via).release_at = Some(Instant::now() + BYPASS_IDLE_RELEASE);
    }

    /// Queue a seek issued while no bypass decoder is live, tagged with the track it
    /// targets, letting the upcoming load tell whether it still applies. Reports whether the
    /// seek was answered: one dropped for want of a track is owed the position that stands.
    pub(super) fn queue_user_seek(&mut self, time: f64) -> bool {
        // The decoder would refuse it and start the track at 0:00.
        if self.is_past_the_end(time) {
            (self.callback)(PlayerEvent::TimeUpdate(
                self.standing_position(),
                self.current_seq,
            ));
            return true;
        }
        match self.current_track_id.clone() {
            Some(track_id) => {
                self.user_seek_override = Some((track_id, time));
                (self.callback)(PlayerEvent::TimeUpdate(time, self.current_seq));
                true
            }
            // A decode failure drops the track identity before the SDK's recovery reload;
            // with nothing to tag, the seek has no load it could survive to.
            None => {
                crate::vprintln!("[SEEK]   queued seek dropped: no track to tag it with");
                false
            }
        }
    }

    /// No tag re-check here: `handle_load` is the only place that discards one for another.
    pub(super) fn take_user_seek_override(&mut self) -> Option<f64> {
        self.user_seek_override.take().map(|(_, time)| time)
    }

    /// The position a bypass stream must open at. Both candidates compete for one slot, and
    /// a loser left armed reaches the next reader of that slot as a fresh seek.
    pub(super) fn take_start_position(&mut self) -> Option<f64> {
        let queued = self.take_user_seek_override();
        let auto_resume = self.pending_resume_seek.take();
        resolve_start_position(queued, auto_resume)
    }

    /// The release un-adopts the stream, so an in-flight seek's ack dies on the identity check
    /// and the pin outlives the track, which is why `stop_decode` clears this same trio when it
    /// retires a decoder. The target is re-emitted rather than re-read: the seek never
    /// converged, so `played_position_secs` still reports pre-seek.
    pub(super) fn settle_seek_on_release(&mut self) {
        if !self.seeking {
            return;
        }
        let position = self.effective_position();
        self.clear_seek_pin();
        (self.callback)(PlayerEvent::StateChange(
            self.settled_state(),
            self.current_seq,
        ));
        (self.callback)(PlayerEvent::TimeUpdate(position, self.current_seq));
    }

    /// The OS would not start a bypass decoder. Ended as `handle_load` ends a refused decode
    /// thread, the stream it replaced silenced first; mode and handle stay, and the next Play
    /// replays from `seek_to`, where this stream was to open.
    pub(super) fn end_track_on_refused_decoder(&mut self, seek_to: Option<f64>) {
        self.silence_bypass_and_arm_release();
        // After the silencing, which names the old stream: no late event of it may pass for a
        // live one now.
        if let Some(via) = self.engaged() {
            let slot = self.slot_mut(via);
            slot.stream_id = None;
            slot.last_pos = seek_to;
        }
        let kind = DeviceErrorKind::Unknown;
        (self.callback)(PlayerEvent::DeviceError(kind));
        self.end_failed_track(
            "the decoder thread could not start".to_string(),
            MediaErrorCode::UnreadableFile,
            Some(kind),
        );
    }

    /// Silence the live bypass stream and arm its backend's release: the ring still holds
    /// DECODE_AHEAD_SECS of audio, and no EndStream means no completion.
    fn silence_bypass_and_arm_release(&mut self) {
        let Some(via) = self.engaged() else {
            return;
        };
        self.send_transport(via, Transport::Pause);
        self.arm_bypass_release(via);
    }

    /// A bypass decoder died mid-stream: the SDK is told why and left on a terminal state.
    /// The resume point is deliberately kept, since the listener never reached the end.
    ///
    /// `cause` decides only two answers: a dead connection holds the queue and keeps the cached
    /// bytes, an unusable source reports a media error and lets it advance. The rest (silencing
    /// the backend, arming its release, clearing the seek pin) is owed either way.
    pub(super) fn settle_bypass_decode_failure(&mut self, error: String, cause: PacketFailure) {
        self.silence_bypass_and_arm_release();
        // The page is waiting on a newer load, and would take this failure for that one's. That
        // load also stops this track's download, which can be seen here before the load itself is.
        let replaced = self.replaced_by_a_load()
            || self
                .current_buffer
                .as_ref()
                .is_some_and(|buffer| buffer.is_cancelled());
        // Cached bytes that will not decode must not stay indexed: every later play would fail
        // the same way, and the load path just refreshed their LRU position. Handed over rather
        // than done here, this being the control thread, which cannot wait on a cache lock held
        // across a disk access. The ONLY retirement for a bypass decoder's failure: its
        // `DecodeFailed` never reaches the arm that drains the shared channel.
        // A stall is the case this must not touch: those bytes decoded fine until they
        // stopped arriving, and evicting them would cost a re-download of a good file.
        if cause == PacketFailure::Source
            && let Some(seen) = self.cached
            && let Some(tid) = self.current_track_id.clone()
        {
            crate::player::cache::AudioCache::drop_entry_detached(tid, seen);
        }
        match cause {
            _ if replaced => {}
            // No `MediaError`: TIDAL reads one as an unreadable file, and a track whose bytes
            // stopped arriving is not. The text is already logged by the caller; what crosses
            // to the page is the bare fact, as on the shared path.
            PacketFailure::Network => {
                crate::verr!("[BYPASS] Network lost, stopping the player");
                (self.callback)(PlayerEvent::NetworkLost {
                    seq: self.current_seq,
                    announced: self.duration_announced,
                });
                // A probe that lost the network announced no length, and the SDK's load() awaits
                // one with no timeout: 0, as `end_failed_track` settles every other early failure.
                if !self.duration_announced {
                    (self.callback)(PlayerEvent::Duration(
                        0.0,
                        self.current_seq,
                        self.current_product_id.clone(),
                    ));
                }
            }
            // Before its length reached the page the track failed opening, as a load fails: it
            // is named for the page to refuse, and the SDK's load is settled.
            PacketFailure::Source if !self.duration_announced => {
                self.end_failed_track(error, MediaErrorCode::UnreadableFile, None);
                return;
            }
            PacketFailure::Source => (self.callback)(PlayerEvent::MediaError {
                error,
                code: MediaErrorCode::UnreadableFile,
                seq: self.current_seq,
                product_id: None,
                cause: None,
            }),
        }
        // The SDK's same-track recovery reload rebuilds instead of resuming a dead decoder.
        self.set_committed_track(None);
        self.has_track = false;
        self.is_playing = false;
        self.clear_seek_pin();
        self.exclusive.seek_tx = None;
        self.asio.seek_tx = None;
        self.current_track_id = None;
        self.idle_state = PlaybackState::Stopped;
        self.governor.buffer_progress().set_playback_active(false);
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Stopped,
            self.current_seq,
        ));
    }

    /// Where playback actually is, asked of the backend that owns it. `played_samples` (the
    /// cpal counter) sits frozen at the last shared position while ASIO or exclusive is
    /// engaged, since neither bypass backend writes it. `None` before anything played.
    pub(super) fn live_position_secs(&self) -> Option<f64> {
        let bypass = self.last_bypass_position();
        if self.engaged().is_some() {
            return bypass;
        }
        let shared = self.effective_position();
        // What exclusive left behind is newer than the shared counter.
        bypass.or((shared > 0.0).then_some(shared))
    }

    /// Where the next Play starts, or where playback is.
    pub(super) fn standing_position(&self) -> f64 {
        self.user_seek_override
            .as_ref()
            .map(|(_, time)| *time)
            .or_else(|| self.live_position_secs())
            .unwrap_or(0.0)
    }

    /// Where a bypass output last stood. In shared this is what exclusive left, `None` once a
    /// load or a switch on the held bytes took over.
    pub(super) fn last_bypass_position(&self) -> Option<f64> {
        self.slot(self.engaged().unwrap_or(Bypass::Exclusive))
            .last_pos
    }

    /// Where `replayed` resumes: `live`, a floor-free position measured on the held buffer, else
    /// what `resume_store` holds for it. `live` is dropped once a newer load published a source.
    pub(super) fn resume_position(
        &self,
        live: Option<f64>,
        replayed: Option<&crate::state::TrackInfo>,
    ) -> Option<f64> {
        live.filter(|_| self.buffer_load_gen.is_some_and(super::is_published_by))
            .or_else(|| {
                replayed.and_then(|track| {
                    self.resume_store
                        .get(crate::player::canonical_track_id(&track.url))
                })
            })
    }

    /// A bypass decoder is still opening its stream: only it sends the length `load()` awaits.
    /// A track that failed is no longer held, and owes nothing here.
    pub(super) fn awaits_length(&self) -> bool {
        self.has_track && !self.duration_announced
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/bypass/fixture.rs"]
mod fixture;
