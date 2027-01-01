mod awaited;
mod failed;
mod reassert;

pub(super) use awaited::AwaitedLoad;

use super::PlayerThread;
#[cfg(not(target_os = "macos"))]
use super::bypass::queued_seek_survives;
use super::decode::{DecodeThreadConfig, spawn_decode_thread};
use super::output::{
    format_duration_mmss, format_sample_rate, open_output_stream, probe_audio_format,
};
use crate::player::resume::RESUME_MIN_SECONDS;
use crate::player::{
    DeviceErrorKind, LoadRequest, MediaErrorCode, MediaFormatSnapshot, PlaybackState, PlayerEvent,
    ResumePolicy, current_gen, format_ms, short_id,
};
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;

/// The queued seek names where the listener asked to be, the auto-resume only where they left
/// off. Every reader of the pair answers here; none can disagree with the one consuming it.
pub(super) fn resolve_start_position(queued: Option<f64>, auto_resume: Option<f64>) -> Option<f64> {
    queued.or(auto_resume)
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(super) fn resolve_resume_policy(
        &self,
        resume_policy: ResumePolicy,
        track_id: &str,
    ) -> Option<f64> {
        match resume_policy {
            ResumePolicy::Disabled => {
                if self.allow_startup_auto_resume {
                    self.resume_store.get(track_id)
                } else {
                    None
                }
            }
            // Position 0, whatever the store holds: a fresh play instance of the same
            // track must not inherit where the previous instance stopped, and the SDK
            // seeks its own load after `active`.
            ResumePolicy::Restart | ResumePolicy::SdkSeeks => None,
            ResumePolicy::Auto => self.resume_store.get(track_id),
            ResumePolicy::Explicit(t) | ResumePolicy::Cast(t) => {
                if t.is_finite() && t > RESUME_MIN_SECONDS {
                    Some(t)
                } else {
                    None
                }
            }
        }
    }

    /// The same answer, consuming neither candidate: a load announces where it will open
    /// before the backend that consumes the pair has been chosen.
    fn start_position(&self) -> Option<f64> {
        #[cfg(not(target_os = "macos"))]
        let queued = self.user_seek_override.as_ref().map(|(_, time)| *time);
        #[cfg(target_os = "macos")]
        let queued: Option<f64> = None;
        resolve_start_position(queued, self.pending_resume_seek)
    }

    /// Announce a track that is loaded and silent. The bypass backends open their device on
    /// another thread, which costs seconds on a rate-locked interface; the frontend otherwise
    /// keeps the `active` it last had and runs its own clock over a stream yet to start.
    #[cfg(not(target_os = "macos"))]
    fn announce_loaded(&self) {
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Ready,
            self.current_seq,
        ));
    }

    pub(super) fn handle_load(
        &mut self,
        req: LoadRequest,
        #[cfg_attr(target_os = "macos", expect(unused_variables))] auto_play: bool,
    ) -> bool {
        let LoadRequest {
            buffer,
            load_gen,
            seq: event_seq,
            track_id,
            product_id,
            resume_policy,
            load_start,
            cached,
            format,
            gains,
        } = req;
        if load_gen != current_gen() {
            crate::vprintln!("[LOAD #{load_gen}] stale Load, ignoring");
            // Nothing else will ever read this buffer, and an adopted preload's download is
            // held by no one else.
            buffer.cancel_download();
            return false;
        }
        self.own_events_of(load_gen);
        buffer.follow_owner(self.event_owner.clone());
        self.orphaned = false;
        // A load supersedes whatever was fading. Manual skip keeps today's cut. Everything that
        // follows sits under the gate on purpose: a Load this thread discards commits to nothing,
        // with no fade to supersede and no refusal to forget. The generation that retired it
        // may itself die to an HTTP error, and no failure path cancels a fade.
        self.cancel_crossfade();
        // A different track will stage a different next one; a past refusal
        // says nothing about it.
        self.xfade_refused_url = None;

        if let Some(ref prev) = self.current_track_id
            && *prev != track_id
        {
            self.resume_store.clear(prev);
        }

        // Buffer, id and format still name the outgoing track, skipped or not.
        self.store_finished_ciphertext();
        self.current_track_id = Some(track_id.clone());
        self.current_product_id = product_id;
        // Set, never kept: a load that names none plays untouched, not at the last track's.
        self.current_gains = gains;
        self.set_committed_track(Some(crate::player::track_identity::CommittedTrack {
            id: track_id.clone(),
            format: format.clone(),
        }));
        // A seek made while this load fetched is newer than whatever its policy says.
        let sought = self
            .awaited_load
            .take_if(|load| load.generation == load_gen)
            .and_then(|load| load.seek);
        self.pending_resume_seek =
            sought.or_else(|| self.resolve_resume_policy(resume_policy, &track_id));
        self.current_seq = event_seq;
        #[cfg(not(target_os = "macos"))]
        {
            self.load_seq = event_seq;
        }
        self.buffer_load_gen = Some(load_gen);
        self.cached = cached;
        self.current_format = format;
        // Invalidated until this load's probe emits a fresh one (the ASIO/exclusive
        // branches never do -> stays None, and a re-assert cannot send a stale format).
        self.last_media_format = None;
        self.duration_announced = false;
        // A bypass decoder tells it later: the last track's would answer for this one until then.
        self.current_duration = 0.0;
        self.buffer_stalled = false;
        self.pending_complete = false;
        self.drain_watch = Default::default();
        // A fresh load announces Ready; a seek settled on it must put Ready back, not the
        // Stopped or Paused the previous track left behind.
        self.idle_state = PlaybackState::Ready;

        // `product` is on this line because the raw `player.load` args are redacted; an
        // absent id (which costs this track its length for good) is otherwise unobservable.
        crate::vprintln!(
            "[LOAD #{load_gen}] handle_load enter | cached={} | track={} | product={:?}",
            cached.is_some(),
            short_id(&track_id, 60),
            self.current_product_id.as_deref()
        );
        let handle_start = std::time::Instant::now();

        // Cancel previous playback
        #[cfg(not(target_os = "macos"))]
        {
            self.exclusive.reset_for_load(&track_id);
            self.asio.reset_for_load(&track_id);
            // Re-anchor the ASIO progress watchdog: a stale timer from a prior stream (e.g. after
            // a shared fallback) must not trip 2s into the fresh track before its clock re-arms it.
            #[cfg(target_os = "windows")]
            {
                self.asio_watchdog_at = None;
            }
            // A queued user seek carries the track it was issued against, which is what lets
            // it survive the re-arm of that same track: outliving the load it waits for is
            // its whole purpose.
            if sought.is_some()
                || !queued_seek_survives(
                    self.user_seek_override.as_ref().map(|(id, _)| id.as_str()),
                    &track_id,
                    resume_policy,
                )
            {
                self.user_seek_override = None;
            }
        }
        if let Some(ref old_buf) = self.current_buffer {
            old_buf.cancel();
        }
        self.stop_decode();
        // Here and not where shared opens: a bypass output never moves it, and would leave the last
        // track's position to answer for this one.
        self.played_samples.store(0, Relaxed);

        // The bar snaps to where the load opens instead of lingering on the previous track until
        // the backend's first report. Not a `TimeUpdate`: the SDK adopts those as its position,
        // and until its load() resolves it holds the one it was given (a launch restore).
        (self.callback)(PlayerEvent::StartPosition(
            self.start_position().unwrap_or(0.0),
            self.current_seq,
        ));

        let teardown_ms = handle_start.elapsed().as_secs_f64() * 1000.0;
        let decode_start = std::time::Instant::now();

        // A play that raced ahead of this load (tagged by load_gen) is FOLDED into the
        // bypass stream's own start (start_paused=false) instead of a separate Play: the
        // decoder sends StartStream only after probing; a separate Play would race the
        // adoption. Same intent-travels-with-the-command shape as want_play.
        #[cfg(not(target_os = "macos"))]
        let deferred_play = self.pending_play == Some(load_gen);
        // A page load seeks for itself, later: until then its position is not known here, and the
        // 0 a bypass spawn records for it is dropped.
        #[cfg(not(target_os = "macos"))]
        let page_owns_position =
            resume_policy == ResumePolicy::SdkSeeks && self.start_position().is_none();

        #[cfg(not(target_os = "macos"))]
        self.retake_output();

        // A paused restore enters paused, a deferred play folds into the start. Skipped for a
        // track this output cannot play (rate or format), leaving it shared without re-engaging.
        #[cfg(not(target_os = "macos"))]
        if let Some(via) = self.engaged()
            && self.slot(via).skip_track.as_deref() != Some(track_id.as_str())
        {
            match self.start_bypass(buffer.clone(), !(auto_play || deferred_play)) {
                super::bypass::BypassStart::Started => {
                    if deferred_play {
                        self.pending_play = None;
                        self.governor.buffer_progress().set_playback_active(true);
                        crate::vprintln!(
                            "[PLAY]   deferred play folded into {} start (load #{load_gen})",
                            via.name()
                        );
                    }
                    crate::vprintln!(
                        "{} Progressive decode started ({:.0}ms setup)",
                        via.tag(),
                        decode_start.elapsed().as_secs_f64() * 1000.0
                    );
                    if page_owns_position {
                        self.slot_mut(via).last_pos = None;
                    }
                    self.announce_loaded();
                    return true;
                }
                // Already ended, like every failed load below.
                super::bypass::BypassStart::Refused => return false,
                super::bypass::BypassStart::NotEngaged => {}
            }
        }

        // Shared mode
        let total_len = buffer.total_len();
        // A load that fails below never installs the buffer: its download ends with it.
        let unplayed = buffer.download_guard();

        let probe = match probe_audio_format(&buffer) {
            Ok(p) => p,
            // Replaced by a newer load, which ended this download, or by a stop. The page would
            // take the failure for the track it now waits on.
            Err(e) if load_gen != current_gen() => {
                crate::vprintln!("[LOAD #{load_gen}] replaced while its header was read: {e}");
                self.abandon_failed_load();
                return false;
            }
            Err(e) => {
                crate::vprintln!("[ERROR]  {e}");
                self.end_failed_track(e, MediaErrorCode::UnreadableFile, None);
                return false;
            }
        };
        let probe_ms = decode_start.elapsed().as_secs_f64() * 1000.0;
        crate::vprintln!("[LOAD #{load_gen}] probe: {}", format_ms(probe_ms));

        let source_sample_rate = probe.sample_rate;
        let source_channels = probe.channels;
        let source_duration = probe.duration;
        let source_bit_depth = probe.bit_depth;
        let source_codec = probe.codec;

        self.current_duration = source_duration;
        self.decoded_samples.store(0, Relaxed);

        // Emit version once (fire-once at first load)
        if !self.version_emitted {
            self.version_emitted = true;
            (self.callback)(PlayerEvent::Version(crate::player::NATIVE_PLAYER_VERSION));
        }

        let device = match self.resolve_output_device(super::device::OpenBy::Load) {
            Ok(d) => d,
            Err(kind) => {
                self.end_failed_track(
                    "no audio output device".to_string(),
                    MediaErrorCode::UnreadableFile,
                    Some(kind),
                );
                return false;
            }
        };

        let cpal_start = std::time::Instant::now();
        let opened = match open_output_stream(
            &device,
            source_sample_rate,
            source_channels,
            &self.output_gain(),
        ) {
            Ok(o) => o,
            Err(failure) => {
                let kind = failure.device_error();
                (self.callback)(PlayerEvent::DeviceError(kind));
                self.end_failed_track(
                    "the output device refused to open".to_string(),
                    MediaErrorCode::UnreadableFile,
                    Some(kind),
                );
                return false;
            }
        };
        let cpal_ms = cpal_start.elapsed().as_secs_f64() * 1000.0;
        crate::vprintln!("[LOAD #{load_gen}] output open: {}", format_ms(cpal_ms));

        let actual_rate = opened.rate;
        let actual_channels = opened.channels;
        let stream = opened.stream;
        let ring_producer = opened.producer;
        let epoch = opened.epoch;
        self.cpal_epoch = Some(Arc::clone(&epoch));
        self.cpal_muted = Some(opened.muted);
        self.cpal_mute_ack = Some(opened.mute_ack);
        self.cpal_stream_error = Some(opened.stream_error);
        // An output is open again: the loss that armed a reopen is behind it.
        self.reopen_default_on_arrival = false;
        self.played_samples = opened.played_samples;
        self.cpal_xfade = Some(opened.xfade);
        // A fresh stream starts its own generation count at zero.
        self.xfade_seen_gen = 0;

        self.sample_rate = actual_rate;
        self.channels = actual_channels;

        // Built only now: `self.sample_rate` reads the stream actually opened above, not the
        // previous track's rate (or the session's initial 44100) that stood here before the
        // device was touched. A load that fails to open returns above and emits no format
        // event, which beats announcing a format for a track that never opened.
        let media_format = MediaFormatSnapshot {
            codec: source_codec,
            sample_rate: source_sample_rate,
            output_sample_rate: self.sample_rate,
            bit_depth: source_bit_depth,
            channels: source_channels,
            bytes: total_len,
        };
        self.last_media_format = Some(media_format);
        (self.callback)(media_format.to_event());

        let (decode_cmd_tx, decode_cmd_rx) = mpsc::channel();
        let (decode_event_tx, decode_event_rx) = mpsc::channel();
        let decoded_samples = self.decoded_samples.clone();

        let decode_buffer = buffer.clone();
        let reader_cancel = Arc::new(AtomicBool::new(false));
        self.decode_reader_cancel = Some(reader_cancel.clone());
        let Some(decode_handle) = spawn_decode_thread(DecodeThreadConfig {
            buffer: decode_buffer,
            producer: ring_producer,
            decoded_samples,
            cmd_rx: decode_cmd_rx,
            event_tx: decode_event_tx,
            output_rate: actual_rate,
            output_channels: actual_channels,
            epoch,
            reader_cancel,
        }) else {
            // Same shape as the cpal-open failure above. The endpoint is open but nothing
            // will feed it; the load is abandoned rather than announced as Ready.
            let kind = DeviceErrorKind::Unknown;
            (self.callback)(PlayerEvent::DeviceError(kind));
            self.end_failed_track(
                "the decode thread could not start".to_string(),
                MediaErrorCode::UnreadableFile,
                Some(kind),
            );
            return false;
        };

        self.cpal_stream = Some(super::OpenStream {
            stream,
            #[cfg(target_os = "windows")]
            output: self.open_output(&device),
        });
        self.decode_cmd_tx = Some(decode_cmd_tx);
        self.decode_event_rx = Some(decode_event_rx);
        self.decode_handle = Some(decode_handle);
        unplayed.disarm();
        self.set_current_buffer(buffer);
        self.has_track = true;
        self.is_playing = false;
        // Where a parked switch or a draining teardown lands. Folding the queued seek into the
        // slot the pre-seek reads applies it here instead of swallowing it; taking it stops the
        // drift into whichever bypass mode returns.
        #[cfg(not(target_os = "macos"))]
        if let Some(queued) = self.take_user_seek_override() {
            self.pending_resume_seek = Some(queued);
        }

        // A first bind, or a binding the new stream left behind (another device, or a default
        // Windows moved while no signal reached the player).
        #[cfg(target_os = "windows")]
        if self.volume_sync.is_none() {
            self.init_volume_sync();
        } else {
            self.rebind_stale_session();
        }

        // Pre-seek
        if let Some(pos) = self.pending_resume_seek {
            self.send_reposition(pos);
            crate::vprintln!("[LOAD #{load_gen}] pre-seek to {:.1}s (decode paused)", pos);
        }

        // Announced even when the container declares no length (0, the SDK's unknown sentinel): the
        // page learns which track Rust holds from this event, and its position, state and end are
        // taken for another track's until it does. The exclusive and ASIO backends report theirs
        // whatever it is. Once a newer load has published its source, this length goes out as
        // `HeldDuration`.
        let length = if super::is_published_by(load_gen) {
            PlayerEvent::Duration
        } else {
            PlayerEvent::HeldDuration
        };
        (self.callback)(length(
            self.current_duration,
            self.current_seq,
            self.current_product_id.clone(),
        ));
        self.duration_announced = true;

        let bitrate = if self.current_duration > 0.0 {
            (total_len as f64 * 8.0 / self.current_duration / 1000.0) as u32
        } else {
            0
        };
        let bitrate_bps = if self.current_duration > 0.0 {
            (total_len as f64 / self.current_duration) as u64
        } else {
            0
        };
        {
            let bp = self.governor.buffer_progress();
            bp.bitrate_bps.store(bitrate_bps, Relaxed);
            bp.total_len.store(total_len, Relaxed);
            if let Some(ref buf) = self.current_buffer {
                bp.written.store(buf.written(), Relaxed);
                bp.read_pos.store(buf.read_cursor(), Relaxed);
            }
        }

        crate::vprintln!(
            "[CODEC]  {} / {}ch | {} kbps | {}",
            format_sample_rate(source_sample_rate),
            source_channels,
            bitrate,
            format_duration_mmss(self.current_duration)
        );
        crate::vprintln!(
            "[LOAD #{load_gen}] pipeline: teardown={} probe={} output={} total={}{}",
            format_ms(teardown_ms),
            format_ms(probe_ms),
            format_ms(cpal_ms),
            format_ms(handle_start.elapsed().as_secs_f64() * 1000.0),
            if cached.is_some() {
                " (CACHE HIT)"
            } else {
                " (streaming)"
            }
        );
        crate::vprintln!(
            "[LOAD #{load_gen}] ready in {} (from load_with_policy entry)",
            format_ms(load_start.elapsed().as_secs_f64() * 1000.0)
        );

        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Ready,
            self.current_seq,
        ));

        // Honor a play that raced ahead of this load. Tagged by load_gen: a
        // play meant for a track the user has since skipped past is not applied
        // here (that intent's generation won't match this one).
        if self.pending_play == Some(load_gen) {
            self.pending_play = None;
            crate::vprintln!("[PLAY]   applying deferred play for load #{load_gen}");
            self.handle_play();
        }
        true
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/load.rs"]
mod tests;
