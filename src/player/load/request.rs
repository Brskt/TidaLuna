use super::sources::{start_stream_load, try_cache_hit, try_preload_hit};
use super::{
    LoadContext, LoadIntent, LoadRequest, LoadSettleGuard, LoadStart, LoadStep, ResumePolicy,
    SegmentUrls,
};
use crate::player::buffer::RamBuffer;
use crate::player::normalization::TrackGains;
use crate::player::resume;
use crate::player::track_identity::{print_track_banner, retained_identity};
use crate::player::{
    Continuation, LoadOrigin, MediaErrorCode, Player, PlayerCommand, begin_load,
    canonical_track_id, continue_load, current_gen, format_bytes, next_event_seq,
    refresh_retained_credential, short_id,
};
use crate::state::{CURRENT_TRACK, HTTP_CLIENT_PLAYBACK, StreamSource, TrackInfo, status_may_pass};
use crate::util::byte_cap::ByteBudget;
use futures_util::stream::{self, StreamExt};
use tokio_util::sync::CancellationToken;

impl Player {
    /// `load_gen` is minted by the caller, which is where it is decided whose load this is and
    /// whether it may start at all. Answers the event generation every event of this load
    /// carries. Starting a load cannot fail: its failures settle later, as `LoadFailed`.
    fn load_with_policy(
        &self,
        track: TrackInfo,
        resume_policy: ResumePolicy,
        auto_play: bool,
        load_gen: u32,
    ) -> u32 {
        let _ = self.send_cmd(PlayerCommand::LoadStarted {
            generation: load_gen,
        });
        let event_seq = next_event_seq();
        crate::vprintln!("[LOAD #{load_gen}] start");
        print_track_banner(&track.format, track.product_id.as_deref());

        if let Some(prev) = self
            .load_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev.abort();
        }

        // Cancel the previous track's download; a skip must not leak it streaming a
        // full file into RAM (start_download races this token).
        let cancel_token = CancellationToken::new();
        if let Some(prev) = self
            .download_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(cancel_token.clone())
        {
            prev.cancel();
        }

        // Reset governor buffer progress: stale counters from the previous track
        // would otherwise throttle the new download.
        self.governor.reset_buffer_progress();

        {
            let mut lock = CURRENT_TRACK.lock().unwrap_or_else(|e| e.into_inner());
            // Stamped with the generation the caller minted, well before this write: a reader
            // sampling the generation apart could see it while the slot still held the previous
            // track.
            // The slot retains its own copy of the track.
            lock.publish_load(load_gen, Some(track.clone()));
        }

        let ctx = LoadContext {
            load_gen,
            event_seq,
            load_start: std::time::Instant::now(),
            resume_policy,
            auto_play,
            cmd_tx: self.cmd_tx.clone(),
            format: track.format.clone(),
            product_id: track.product_id.clone(),
            gains: track.gains,
            cancel_token,
            governor: self.governor.clone(),
            budget: ByteBudget::new(self.load_budget_bytes),
        };

        let handle = self.rt_handle.spawn(async move {
            let _settle = LoadSettleGuard {
                cmd_tx: ctx.cmd_tx.clone(),
                generation: ctx.load_gen,
            };
            let track_id = canonical_track_id(&track.url);

            // The track being loaded stops being the "next" one here, whichever of
            // the three branches below serves it. Only the preload-hit branch used
            // to clear the staged record. A cache hit (which returns first, and
            // is what a preload deliberately skips fetching for) left it naming the
            // track that is now playing.
            crate::audio::preload::clear_next_track_if_match(track_id).await;

            if let LoadStep::Handled = try_cache_hit(&ctx, track_id, &track.key).await {
                crate::audio::preload::release_unserved_staging(track_id).await;
                return;
            }
            if let LoadStep::Handled = try_preload_hit(&ctx, &track, track_id).await {
                return;
            }
            // After the take, never before: a staging whose bytes the take could still adopt
            // belongs to this load until it has asked.
            crate::audio::preload::release_unserved_staging(track_id).await;
            start_stream_load(&ctx, &track.url, &track.key, track_id).await;
        });

        *self.load_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);

        event_seq
    }

    /// `opening` is unused by a re-assert in place, which keeps its position, and by a restart,
    /// which opens at 0.
    pub fn load(&self, track: TrackInfo, intent: LoadIntent, opening: ResumePolicy) {
        let LoadIntent { restart, want_play } = intent;
        // Idempotent reconcile: when the SDK re-loads the track currently COMMITTED in
        // the pipeline, either restart it (a fresh play instance) or resume it in place
        // (a keep-position re-assert), without a full rebuild. A match needs the committed
        // track (set by the player thread in handle_load), not the requested one alone: a
        // duplicate load racing a still-in-flight load of a different track cannot falsely
        // match and touch a stale pipeline. stop() is
        // pause-retain, and the committed track survives. A genuine track change
        // (different canonical id/format) falls through to a full load.
        let canonical_url_id = canonical_track_id(&track.url);
        // Read before the mirror: a mint landing between the two reads (flush's lock-free
        // advance or rearm) then outranks the replay a re-assert may arm on the thread.
        let read_gen = current_gen();
        let same_committed = {
            let committed = self
                .committed_track
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            committed
                .as_ref()
                .is_some_and(|c| c.names(canonical_url_id, &track.format))
        };
        // A newer load may have published over the committed track, which is then loaded again.
        let still_the_source = CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retained()
            .is_some_and(|r| canonical_track_id(&r.track.url) == canonical_url_id);
        if same_committed && still_the_source {
            if restart {
                // Fresh play instance (TIDAL minted a new referenceId, threaded here as
                // `restart`): per the SDK's load contract (load = start at 0), restart from 0
                // via a fresh cached load (cache hit, no re-download), auto-playing only if
                // want_play. Reporting position 0 also stops Redux's position-reconcile seek
                // burst that a kept position would otherwise provoke.
                crate::vprintln!(
                    "[LOAD]   same track, fresh play instance -> restart at 0 (want_play={}): {}",
                    want_play,
                    short_id(canonical_url_id, 60)
                );
                self.load_with_policy(
                    track,
                    ResumePolicy::Restart,
                    want_play,
                    begin_load(LoadOrigin::Local),
                );
                return;
            }
            // Takes the new credential, keeps the play instance. The skip below correctly answers
            // "same track?" but must not also mean "still fetchable": every same-track load carries a
            // freshly signed url (HW-measured), and keeping the stale one meant the next reconnect
            // used a signature the CDN had dropped, 403ing the track dead.
            //
            // A refresh, not a rebuild: a quality-swap re-assert still keeps its position; only the
            // credential changes, and `refreshed_fetch_url` is what makes the download read it.
            {
                let mut retained = crate::state::CURRENT_TRACK
                    .lock()
                    .unwrap_or_else(|e| e.into_inner());
                refresh_retained_credential(
                    retained.retained_mut(),
                    canonical_url_id,
                    &track.url,
                    &track.key,
                    track.product_id.as_deref(),
                );
            }
            // Same-track re-assert keeping the play instance (a quality-swap re-load):
            // resumes if PLAYING pre-stop (resume_on_reassert), or if want_play is set --
            // click-to-play on a restored paused track is stop+load(same) with NO
            // player.play (SDK-verified): want_play is the only resume signal then.
            crate::vprintln!(
                "[LOAD]   idempotent reload skipped (same committed track, want_play={}): {}",
                want_play,
                short_id(canonical_url_id, 60)
            );
            // The id travels with the re-assert: this branch never reaches `handle_load`, which
            // is the only other place the thread learns which track it is measuring. Dropping
            // it here left a gapless-advanced track nameless for the rest of its life.
            let _ = self.send_cmd(PlayerCommand::ReassertResume {
                want_play,
                product_id: track.product_id.clone(),
                track_id: canonical_url_id.to_string(),
                read_gen,
            });
            return;
        }
        // `want_play` carries the SELECT's play intent: the page sends no player.play of its own.
        // A seek kept for the track's last play instance is not this one's, even with another track
        // asked for in between.
        let opening = if restart {
            ResumePolicy::Restart
        } else {
            opening
        };
        self.load_with_policy(track, opening, want_play, begin_load(LoadOrigin::Local));
    }

    /// A load over whatever plays, as `start` says: the Connect receiver's, on a controller's
    /// behalf. The renderer's completion-time advance carries its own load on instead
    /// ([`Player::advance`]). Answers the event generation every event of the load carries.
    pub fn load_and_play(
        &self,
        source: StreamSource,
        product_id: Option<String>,
        start: impl Into<LoadStart>,
    ) -> u32 {
        let start = start.into();
        // Unity by construction: the controller's track is not one the page's normalization names.
        self.load_with_policy(
            source.into_track(product_id, TrackGains::UNITY),
            start.resume_policy,
            start.auto_play,
            begin_load(start.origin),
        )
    }

    /// The completion-time advance: play the track staged as next, if the load it was staged
    /// under is still the current one. Taking the record proved it (`next_is_current`), but this
    /// runs in a spawned task holding no lock, and a controller's load can take the player between
    /// the take and this mint.
    pub fn advance(&self, next: crate::state::RetainedTrack) -> Continuation {
        let Some(load_gen) = continue_load(next.load_gen) else {
            return Continuation::Superseded;
        };
        self.load_with_policy(next.track, ResumePolicy::Disabled, true, load_gen);
        Continuation::Started
    }

    /// Load a DASH stream by fetching init + media segments and concatenating them. Answers the
    /// event generation every event of the load carries.
    pub fn load_dash(
        &self,
        init_url: String,
        segment_urls: SegmentUrls,
        format: String,
        product_id: Option<String>,
        gains: TrackGains,
        start: impl Into<LoadStart>,
    ) -> u32 {
        let start = start.into();
        // The IPC channel and the Connect receiver both reach this function, which cannot tell them
        // apart: `start` carries the origin, for the staged-next guard.
        let load_gen = begin_load(start.origin);
        let _ = self.send_cmd(PlayerCommand::LoadStarted {
            generation: load_gen,
        });
        let event_seq = next_event_seq();
        crate::vprintln!(
            "[DASH-LOAD #{load_gen}] start - {} segments",
            segment_urls.len()
        );
        print_track_banner(&format, product_id.as_deref());

        if let Some(prev) = self
            .load_handle
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev.abort();
        }
        // The previous track's download too: the player thread may be waiting on its header, and
        // takes no other command until it ends. A DASH load puts no token of its own in the slot.
        if let Some(prev) = self
            .download_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .take()
        {
            prev.cancel();
        }
        self.governor.reset_buffer_progress();

        // DASH isn't replayable via load_and_play (segmented); clear the
        // retained source: a post-DASH play re-arms nothing, not a stale track.
        CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publish_load(load_gen, None);

        let cmd_tx = self.cmd_tx.clone();
        // One for the whole load: the init and every segment in flight draw on it together.
        let budget = ByteBudget::new(self.load_budget_bytes);
        let handle = self.rt_handle.spawn(async move {
            let _settle = LoadSettleGuard {
                cmd_tx: cmd_tx.clone(),
                generation: load_gen,
            };
            let load_start = std::time::Instant::now();
            let is_stale = || current_gen() != load_gen;

            let fail = |(code, error): (MediaErrorCode, String)| {
                crate::vprintln!("[ERROR]  {error}");
                let _ = cmd_tx.send(PlayerCommand::LoadFailed {
                    error,
                    code,
                    seq: event_seq,
                    load_gen,
                    product_id: product_id.clone(),
                });
            };

            crate::vprintln!("[DASH-LOAD #{load_gen}] fetching init segment...");
            let init_data = match fetch_dash_part(&init_url, DashPart::Init, &budget).await {
                Ok(bytes) => bytes,
                Err(msg) => {
                    fail(msg);
                    return;
                }
            };

            if is_stale() {
                crate::vprintln!("[DASH-LOAD #{load_gen}] stale after init, dropping");
                return;
            }

            crate::vprintln!(
                "[DASH-LOAD #{load_gen}] init: {} | {:.0}ms",
                format_bytes(init_data.len() as u64),
                load_start.elapsed().as_secs_f64() * 1000.0
            );

            let segment_count = segment_urls.len();

            // Fetch segments with bounded concurrency, appending each to the
            // output buffer as it arrives and dropping it immediately. This caps
            // both peak RAM (no transient second copy of the whole file) and the
            // number of simultaneous CDN connections, unlike a join_all that
            // fires every segment request at once. `buffered` preserves order.
            const DASH_MAX_CONCURRENT: usize = 6;

            let mut mp4_data = init_data;
            let mut segments = stream::iter(segment_urls.into_iter().enumerate())
                .map(|(i, url)| {
                    let budget = budget.clone();
                    async move { fetch_dash_part(&url, DashPart::Segment(i), &budget).await }
                })
                .buffered(DASH_MAX_CONCURRENT);

            while let Some(result) = segments.next().await {
                if is_stale() {
                    crate::vprintln!("[DASH-LOAD #{load_gen}] stale mid-fetch, dropping");
                    return;
                }
                match result {
                    Ok(data) => mp4_data.extend_from_slice(&data),
                    Err(msg) => {
                        fail(msg);
                        return;
                    }
                }
            }

            let total_ms = load_start.elapsed().as_secs_f64() * 1000.0;
            crate::vprintln!(
                "[DASH-LOAD #{load_gen}] done: {} segments, {} total in {:.0}ms",
                segment_count,
                format_bytes(mp4_data.len() as u64),
                total_ms
            );

            let buffer = RamBuffer::from_complete(mp4_data);
            let track_id = crate::player::track_identity::dash_track_id(load_gen);
            let _ = cmd_tx.send(PlayerCommand::Load {
                request: LoadRequest {
                    buffer,
                    load_gen,
                    seq: event_seq,
                    track_id,
                    product_id,
                    resume_policy: start.resume_policy,
                    load_start,
                    cached: None,
                    format,
                    gains,
                },
                auto_play: start.auto_play,
            });
        });

        *self.load_handle.lock().unwrap_or_else(|e| e.into_inner()) = Some(handle);
        event_seq
    }

    /// An explicit target seeks there (when past the resume floor); otherwise
    /// fall back to the stored resume position for the track.
    fn resume_policy_for(target_time: Option<f64>) -> ResumePolicy {
        match target_time {
            Some(t) if t.is_finite() && t > resume::RESUME_MIN_SECONDS => ResumePolicy::Explicit(t),
            _ => ResumePolicy::Auto,
        }
    }

    pub fn recover(&self, source: StreamSource, target_time: Option<f64>) {
        // The SDK's `recover` delegate carries only a url and a key: the id comes from the
        // retained source instead. A recover re-fetches the track already playing, never
        // another; the retained id is that track's own.
        let (product_id, gains) = retained_identity(canonical_track_id(&source.url));
        self.load_with_policy(
            source.into_track(product_id, gains),
            Self::resume_policy_for(target_time),
            false,
            begin_load(LoadOrigin::Local),
        );
    }

    /// Re-arm the shared pipeline from a `ReplayRequest`: `Some(position)` seeks
    /// there (past the resume floor; below it starts from the beginning), `None`
    /// restarts; `play` auto-plays. Single entry point for the ReplayRequest
    /// consumer, keeping the dispatch out of flush.rs. `expected_gen` is the load being
    /// re-armed: the same track again, in its owner's name, and only while nothing has minted
    /// since. A re-arm over a newer load would abort it, and over a stop would undo it.
    pub fn rearm(
        &self,
        track: TrackInfo,
        position: Option<f64>,
        play: bool,
        expected_gen: u32,
    ) -> Continuation {
        let Some(load_gen) = continue_load(expected_gen) else {
            return Continuation::Superseded;
        };
        // Honor the caller position directly (live re-arm target, not a
        // resume-store candidate): resume_policy_for would floor sub-1s to Auto
        // and seek a stale persisted offset. Explicit applies the floor itself.
        let policy = match position {
            Some(t) => ResumePolicy::Explicit(t),
            None => ResumePolicy::Disabled,
        };
        self.load_with_policy(track, policy, play, load_gen);
        Continuation::Started
    }
}

/// A part of a DASH stream, named in the failure text its load reports.
#[derive(Debug, Clone, Copy)]
enum DashPart {
    Init,
    Segment(usize),
}

/// The waits before a part is asked for again: a track is dozens of requests, and one brief
/// refusal would lose all of it.
const DASH_RETRY_WAITS: [std::time::Duration; 2] = [
    std::time::Duration::from_millis(500),
    std::time::Duration::from_millis(1500),
];

/// One DASH part whole, or the code and text its load fails with. That text reaches the page and
/// plugins as a `mediaerror`: it keeps each part's exact wording.
async fn fetch_dash_part(
    url: &str,
    part: DashPart,
    budget: &ByteBudget,
) -> Result<Vec<u8>, (MediaErrorCode, String)> {
    let name = match part {
        DashPart::Init => "init".to_string(),
        DashPart::Segment(i) => format!("segment {i}"),
    };
    let mut answer = HTTP_CLIENT_PLAYBACK.get(url, budget).send().await;
    for wait in DASH_RETRY_WAITS {
        if !matches!(&answer, Ok(r) if status_may_pass(r.status())) {
            break;
        }
        tokio::time::sleep(wait).await;
        answer = HTTP_CLIENT_PLAYBACK.get(url, budget).send().await;
    }
    match answer {
        Ok(r) if r.status().is_success() => r.bytes().await.map_err(|e| {
            let text = match part {
                DashPart::Init => format!("DASH init segment: {e}"),
                DashPart::Segment(i) => format!("DASH segment {i} read: {e}"),
            };
            (MediaErrorCode::of_fetch(&e), text)
        }),
        Ok(r) => Err((
            MediaErrorCode::NoSuchFile,
            format!("DASH {name} HTTP {}", r.status()),
        )),
        Err(e) => Err((
            MediaErrorCode::of_fetch(&e),
            format!("DASH {name} request: {e}"),
        )),
    }
}
