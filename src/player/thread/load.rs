use super::PlayerThread;
#[cfg(target_os = "windows")]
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

/// A load on its way to `handle_load`. A seek made meanwhile is for its track: the live pipeline
/// still holds the outgoing one.
pub(super) struct AwaitedLoad {
    pub(super) generation: u32,
    pub(super) seek: Option<f64>,
    /// A pause made meanwhile: the load is delivered without its auto-play.
    pub(super) paused: bool,
}

/// Apply a `LoadSettled` for `generation`: clear `loading_gen` and any play
/// deferred on it. Gen-matched: a stale settle cannot clear a newer load.
pub(super) fn settle_load(
    loading_gen: Option<u32>,
    pending_play: Option<u32>,
    generation: u32,
) -> (Option<u32>, Option<u32>) {
    (
        loading_gen.filter(|&g| g != generation),
        pending_play.filter(|&g| g != generation),
    )
}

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
        #[cfg(target_os = "windows")]
        let queued = self.user_seek_override.as_ref().map(|(_, time)| *time);
        #[cfg(not(target_os = "windows"))]
        let queued: Option<f64> = None;
        resolve_start_position(queued, self.pending_resume_seek)
    }

    /// What a track that failed for good leaves: nothing committed, held, playing or pinned, and
    /// Stopped. Left standing, `has_track` and the position answer for a track that is gone, and
    /// a re-assert minted before the failure resumes a pipeline built from a cancelled buffer.
    /// `current_seq` stays: it names the load any event emitted now belongs to.
    pub(super) fn abandon_failed_load(&mut self) {
        self.set_committed_track(None);
        self.has_track = false;
        self.is_playing = false;
        self.clear_seek_pin();
        #[cfg(target_os = "windows")]
        {
            self.exclusive_seek_tx = None;
            self.asio_seek_tx = None;
        }
        self.current_track_id = None;
        self.played_samples.store(0, Relaxed);
        self.current_duration = 0.0;
        self.idle_state = PlaybackState::Stopped;
        self.governor.buffer_progress().set_playback_active(false);
    }

    /// End the committed track for good, naming its product: the page refuses it, and the
    /// listener's next Play loads it again. `cause` is the device failure reported just before.
    pub(super) fn end_failed_track(
        &mut self,
        error: String,
        code: MediaErrorCode,
        cause: Option<DeviceErrorKind>,
    ) {
        // A completed fade is adopted here, which renames the product the error must name.
        self.cancel_crossfade();
        (self.callback)(PlayerEvent::MediaError {
            error,
            code,
            seq: self.current_seq,
            product_id: self.current_product_id.clone(),
            cause,
        });
        if !self.duration_announced {
            // 0, not a stale `current_duration`: the SDK's load() awaits a length either way.
            (self.callback)(PlayerEvent::Duration(
                0.0,
                self.current_seq,
                self.current_product_id.clone(),
            ));
        }
        self.abandon_failed_load();
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Stopped,
            self.current_seq,
        ));
    }

    /// Announce a track that is loaded and silent. The bypass backends open their device on
    /// another thread, which costs seconds on a rate-locked interface; the frontend otherwise
    /// keeps the `active` it last had and runs its own clock over a stream yet to start.
    #[cfg(target_os = "windows")]
    fn announce_loaded(&self) {
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Ready,
            self.current_seq,
        ));
    }

    pub(super) fn handle_load(
        &mut self,
        req: LoadRequest,
        #[cfg_attr(not(target_os = "windows"), expect(unused_variables))] auto_play: bool,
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
        #[cfg(target_os = "windows")]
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
        #[cfg(target_os = "windows")]
        {
            if let Some(cancel) = self.exclusive_stream_cancel.take() {
                cancel.store(true, Relaxed);
            }
            self.exclusive_seek_tx = None;
            if let Some(cancel) = self.asio_stream_cancel.take() {
                cancel.store(true, Relaxed);
            }
            self.asio_seek_tx = None;
            // A new track invalidates any retained exclusive/asio position.
            self.last_exclusive_pos = None;
            self.last_asio_pos = None;
            // Re-anchor the ASIO progress watchdog: a stale timer from a prior stream (e.g. after
            // a shared fallback) must not trip 2s into the fresh track before its clock re-arms it.
            self.asio_watchdog_at = None;
            // The per-track ASIO/exclusive skips clear when a DIFFERENT track loads (a same-track
            // re-arm keeps them: the unsupported track stays shared instead of re-engaging).
            if self
                .asio_skip_track
                .as_deref()
                .is_some_and(|s| s != track_id.as_str())
            {
                self.asio_skip_track = None;
            }
            if self
                .exclusive_skip_track
                .as_deref()
                .is_some_and(|s| s != track_id.as_str())
            {
                self.exclusive_skip_track = None;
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
            // A new load means the prior stop was a track change, not a real stop:
            // cancel any pending device release; the device is never freed mid-change.
            self.exclusive_release_at = None;
            self.asio_release_at = None;
        }
        if let Some(ref old_buf) = self.current_buffer {
            old_buf.cancel();
        }
        self.stop_decode();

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
        #[cfg(target_os = "windows")]
        let deferred_play = self.pending_play == Some(load_gen);
        // A page load seeks for itself, later: until then its position is not known here, and the
        // 0 a bypass spawn records for it is dropped.
        #[cfg(target_os = "windows")]
        let page_owns_position =
            resume_policy == ResumePolicy::SdkSeeks && self.start_position().is_none();

        // ASIO path (mutually exclusive with WASAPI-exclusive). Same start_paused
        // contract; start_asio_playback consumes the resume position. Skipped for a track the
        // device can't clock in ASIO (RateUnsupported), leaving it shared without re-engaging.
        #[cfg(target_os = "windows")]
        if self.asio_skip_track.as_deref() != Some(track_id.as_str()) {
            match self.start_asio_playback(buffer.clone(), !(auto_play || deferred_play)) {
                super::bypass::BypassStart::Started => {
                    if deferred_play {
                        self.pending_play = None;
                        self.governor.buffer_progress().set_playback_active(true);
                        crate::vprintln!(
                            "[PLAY]   deferred play folded into ASIO start (load #{load_gen})"
                        );
                    }
                    crate::vprintln!(
                        "[ASIO] Progressive decode started ({:.0}ms setup)",
                        decode_start.elapsed().as_secs_f64() * 1000.0
                    );
                    if page_owns_position {
                        self.last_asio_pos = None;
                    }
                    self.announce_loaded();
                    return true;
                }
                // Already ended, like every failed load below.
                super::bypass::BypassStart::Refused => return false,
                super::bypass::BypassStart::NotEngaged => {}
            }
        }

        // Exclusive path. start_paused mirrors ASIO (a paused restore enters paused,
        // a deferred play folds into the start); start_exclusive_playback consumes the
        // resume position. Skipped for a track whose format the device can't do in
        // exclusive (FormatUnsupported), leaving it shared without re-engaging exclusive.
        #[cfg(target_os = "windows")]
        if self.exclusive_skip_track.as_deref() != Some(track_id.as_str()) {
            match self.start_exclusive_playback(buffer.clone(), !(auto_play || deferred_play)) {
                super::bypass::BypassStart::Started => {
                    if deferred_play {
                        self.pending_play = None;
                        self.governor.buffer_progress().set_playback_active(true);
                        crate::vprintln!(
                            "[PLAY]   deferred play folded into exclusive start (load #{load_gen})"
                        );
                    }
                    crate::vprintln!(
                        "[WASAPI] Progressive decode started ({:.0}ms setup)",
                        decode_start.elapsed().as_secs_f64() * 1000.0
                    );
                    if page_owns_position {
                        self.last_exclusive_pos = None;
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
        self.played_samples.store(0, Relaxed);

        // Emit version once (fire-once at first load)
        if !self.version_emitted {
            self.version_emitted = true;
            (self.callback)(PlayerEvent::Version(crate::player::NATIVE_PLAYER_VERSION));
        }

        let device = match self.resolve_output_device(super::device::OpenBy::Request) {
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
        #[cfg(target_os = "windows")]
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
        // whatever it is.
        (self.callback)(PlayerEvent::Duration(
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

    pub(super) fn handle_load_started(&mut self, generation: u32) {
        // Accept only the current generation: a stale LoadStarted (a tokio load
        // racing an IPC load) must not regress loading_gen past a newer load/stop.
        if generation == current_gen() {
            self.stopped_gen = None;
            self.abandoned = false;
            self.loading_gen = Some(generation);
            self.awaited_load = Some(AwaitedLoad {
                generation,
                seek: None,
                paused: false,
            });
        }
    }

    /// A pause made while the load was fetched is newer than the intent it carries.
    pub(super) fn paused_while_fetched(&self, generation: u32) -> bool {
        self.awaited_load
            .as_ref()
            .is_some_and(|load| load.generation == generation && load.paused)
    }

    pub(super) fn handle_load_settled(&mut self, generation: u32) {
        // A `Load` is sent before its settle: one still awaited here failed or was dropped.
        self.awaited_load
            .take_if(|load| load.generation == generation);
        let (loading_gen, pending_play) =
            settle_load(self.loading_gen, self.pending_play, generation);
        self.loading_gen = loading_gen;
        self.pending_play = pending_play;
    }

    pub(super) fn handle_reassert_resume(
        &mut self,
        want_play: bool,
        product_id: Option<String>,
        track_id: String,
        read_gen: u32,
    ) {
        // The caller matched a mirror of this thread's state. Here the state is known: a track
        // this thread dropped (release, failure, idle release) while the retained slot still
        // names it is loaded again for that page, as of `read_gen`, which a later mint outranks.
        self.own_events_of(read_gen);
        let held = self.has_track && self.current_track_id.as_deref() == Some(track_id.as_str());
        if !held
            && let Some(retained) = super::retained_track()
            && crate::player::canonical_track_id(&retained.track.url) == track_id
        {
            crate::vprintln!(
                "[LOAD]   re-assert names {}, which this thread no longer holds; reloading",
                crate::util::fmt::short_id(&track_id, 60)
            );
            self.orphaned = false;
            let play = want_play || self.resume_on_reassert;
            self.request_replay(retained.track, read_gen, play);
            return;
        }
        // Applied only while `track_id` still names the committed track (see the field
        // docs on `ReassertResume`). Erasing instead of refreshing would cost a
        // quality-swapped track its name, and a generation cannot stand in for the id
        // match: the newer load mints its generation before this command is minted.
        let names_committed = self.current_track_id.as_deref() == Some(track_id.as_str());
        if !names_committed {
            crate::vprintln!(
                "[LOAD]   re-assert names {}, committed is {:?}; keeping the live id",
                crate::util::fmt::short_id(&track_id, 60),
                self.current_track_id
                    .as_deref()
                    .map(|id| crate::util::fmt::short_id(id, 60))
            );
        }
        if names_committed && product_id.is_some() {
            self.current_product_id = product_id;
        }
        // A page names the retained track again, by a load of its own.
        if names_committed {
            self.orphaned = false;
        }
        // Same-track re-assert (boombox does stop()+load(same)): its load() awaits
        // `mediaduration` before the instance is seekable, but the idempotent skip
        // never re-runs handle_load: that event is never re-emitted and boombox's
        // load() stalls, dropping later progress-bar seeks. Re-emit Duration (at the
        // committed track's seq), letting the re-load resolve and stay seekable.
        if self.current_duration > 0.0 {
            (self.callback)(PlayerEvent::Duration(
                self.current_duration,
                self.current_seq,
                self.current_product_id.clone(),
            ));
        }
        // Same re-drive for the format snapshot the renderer nulls on every
        // forwarded load (None on ASIO/exclusive-probed tracks -> no stale send).
        if let Some(fmt) = self.last_media_format {
            (self.callback)(fmt.to_event());
        }
        // Resume if the track was playing pre-stop (resume_on_reassert) or the
        // load carried the user's play-intent (want_play); the resume then drives
        // StateChange(Active), resolving boombox's post-duration active await so
        // it applies the assetPosition and completes.
        if self.resume_on_reassert || want_play {
            self.handle_play();
        }
    }

    pub(super) fn handle_load_failed(
        &mut self,
        error: String,
        code: MediaErrorCode,
        seq: u32,
        load_gen: u32,
        product_id: Option<String>,
    ) {
        // Superseded load (stop() keeps its task alive; abort is
        // cooperative): checked at processing time, like handle_load's
        // stale-Load gate; it also covers send/process races.
        if load_gen != current_gen() {
            crate::vprintln!("[LOAD #{load_gen}] stale LoadFailed, ignoring");
            return;
        }
        // The failed load's own owner: a cast's that failed is the controller's to hear.
        self.own_events_of(load_gen);
        // No answer for a page's load: no length follows, which leaves the SDK's load() pending
        // for the page to load again. A cast's controller hears it as any failed fetch.
        let pending = code == MediaErrorCode::NoConnection
            && self.event_owner.get() == crate::player::LoadOrigin::Local;
        let code = match code {
            MediaErrorCode::NoConnection if !pending => MediaErrorCode::NoSuchFile,
            code => code,
        };
        // The SDK's reset() left the replaced track paused; a Play would now resume it under
        // the failed product. Ended at this load's seq, the next Play re-arms the failed track.
        let retire = super::transport::decide_failed_load(self.has_track, self.is_playing)
            == super::transport::FailedLoad::Retire;
        // Ahead of the error for a pending load: the page's state for it has to outlast Stopped.
        if retire && pending {
            self.handle_release(seq);
        }
        // Error first (cause), then Duration(0) (effect): the SDK's load()
        // awaits `mediaduration` with no timeout, and 0 is its own
        // unknown-duration sentinel.
        // The failed load's own id, carried on the command: this runs before
        // `handle_load`; the thread is still committed to the previous track, and
        // `self.current_product_id` would name it instead.
        (self.callback)(PlayerEvent::MediaError {
            error,
            code,
            seq,
            product_id: product_id.clone(),
            cause: None,
        });
        if pending {
            crate::vprintln!("[LOAD #{load_gen}] no answer: left to the page");
        } else {
            (self.callback)(PlayerEvent::Duration(0.0, seq, product_id));
            if retire {
                self.handle_release(seq);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/thread/load.rs"]
mod tests;
