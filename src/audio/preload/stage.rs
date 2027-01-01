//! Staging the next track: the page's preload claims the slot and downloads into it, and the
//! page's cancel empties it.

use super::head::{HEAD_TARGET_BYTES, HEAD_WAIT_TIMEOUT_MS};
use super::preload_state;
use crate::audio::bandwidth::GovernorHandle;
use crate::audio::download::{LOAD_BYTE_BUDGET, fetch_and_decrypt_inner, start_download};
use crate::player::buffer::{DownloadOwner, HeadStatus};
use crate::state::{HTTP_CLIENT_PRELOAD, TrackInfo};
use crate::util::fmt::format_bytes;
use tokio_util::sync::CancellationToken;

const PRELOAD_MAX_BYTES: usize = 32 * 1024 * 1024; // 32 MB

/// Where a staging attempt stopped. Each exit leaves the slot in its own state, and a test tells
/// them apart by this value, not by how long the attempt took.
#[derive(Debug, PartialEq, Eq)]
enum StageOutcome {
    /// Published: its head landed, or the whole-copy fetch brought the entire track.
    Staged,
    /// The whole-copy fetch passed `PRELOAD_MAX_BYTES`.
    TooLarge,
    /// The whole-copy fetch brought no bytes.
    Empty,
    /// Another holder retired this attempt first; the slot is theirs.
    Superseded,
    /// The download ended before its head arrived, and the slot went back at once.
    Ended,
    /// The head did not arrive within `HEAD_WAIT_TIMEOUT_MS`; the download was stopped.
    HeadTimedOut,
}

/// Stage the next track as a stream: publish the buffer while it is still filling, the
/// way the ordinary load path plays a track while downloading it.
///
/// This removes the size ceiling rather than raising it. Holding a whole track in RAM first
/// meant 32 MB, two minutes forty-three of CD FLAC: the fade only worked on a cached library.
///
/// `governor` is the playback's own: the preload shares its link, and an adopted buffer keeps
/// charging the same one.
async fn stage_streaming(
    track: &TrackInfo,
    attempt: u64,
    governor: &GovernorHandle,
) -> anyhow::Result<StageOutcome> {
    // The staging's own: an adopted download keeps drawing on it under its new owner.
    let budget = crate::util::byte_cap::ByteBudget::new(LOAD_BYTE_BUDGET);
    let resp = HTTP_CLIENT_PRELOAD.get(&track.url, &budget).send().await?;
    if !resp.status().is_success() {
        anyhow::bail!("Upstream status: {}", resp.status());
    }

    let total_len = resp.content_length().unwrap_or(0);
    if total_len == 0 {
        // A streaming buffer needs a total length; without one the only option is the
        // whole-copy fetch, the single place a ceiling still earns its keep because nothing
        // else bounds a body of unknown size. The response already in hand goes with it:
        // leaving it to issue a second GET held this one open with its body unread, and on
        // HTTP/1.1 that connection is neither drained nor reusable until it drops.
        let Ok(fetched) = fetch_and_decrypt_inner(
            &track.url,
            &track.key,
            Some(PRELOAD_MAX_BYTES),
            DownloadOwner::Preload,
            resp,
            governor,
        )
        .await?
        else {
            return Ok(StageOutcome::TooLarge);
        };
        if fetched.data.is_empty() {
            return Ok(StageOutcome::Empty);
        }
        // Built once, here: the ciphertext lives inside the buffer's shared state from the
        // start and survives any number of cheap reader clones.
        let published = preload_state().publish(
            attempt,
            track,
            crate::player::buffer::RamBuffer::from_complete_with_ciphertext(
                fetched.data,
                fetched.ciphertext,
            ),
        );
        return Ok(if published {
            StageOutcome::Staged
        } else {
            StageOutcome::Superseded
        });
    }

    let cancel = CancellationToken::new();
    let (buffer, writer) = crate::player::buffer::RamBuffer::new(
        total_len,
        DownloadOwner::Preload,
        cancel.clone(),
        governor.clone(),
    );
    // A clone kept for the window before the buffer is published: until then no other holder
    // exists, and a disposal has to reach this download somehow. Clearing it at adoption is
    // safe because the buffer carries the same token. Refused means this attempt lost its claim
    // while the response was in flight, before `start_download`, so there is no download left
    // running.
    if !preload_state().arm_download(attempt, cancel.clone()) {
        return Ok(StageOutcome::Superseded);
    }
    start_download(resp, track.url.clone(), track.key.clone(), writer);

    // Published NOW, while the buffer is still empty, so a load for this same track adopts the
    // download already running instead of opening a second one. Publishing only after the head
    // landed left the whole head wait, up to eight seconds, where the one reader that could
    // reuse this work could not see it and fetched the file again in parallel. Readers that
    // cannot take an unfilled buffer are held back by `peek_data`'s own head check. Refused
    // means another attempt has already retired this one: nothing left to undo.
    if !preload_state().publish(attempt, track, buffer.clone()) {
        return Ok(StageOutcome::Superseded);
    }

    // Awaited HERE, in this async task, never on the player thread. A probe of a buffer
    // whose head has not arrived can stall that thread for thirty seconds.
    let head_target = HEAD_TARGET_BYTES.min(total_len);
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(HEAD_WAIT_TIMEOUT_MS);
    loop {
        match buffer.head_status(head_target) {
            HeadStatus::Landed => break,
            // Its own exit, deliberately not the cancelled one below. A cancelled token
            // means some other holder has already retired this attempt, which is why that
            // exit leaves the slot alone. Nothing retired anything here (the download
            // ended by itself), and this task owes the cleanup the deadline owes.
            HeadStatus::Ended(cause) => {
                // The download is over: `abandon` takes the slot back, its cancel stopping nothing.
                preload_state().abandon(attempt, &cancel);
                match cause {
                    Some(cause) => crate::vprintln!(
                        "[PRELOAD] Download died at {} of {}, not staging: {cause}",
                        format_bytes(buffer.written()),
                        format_bytes(head_target)
                    ),
                    None => crate::vprintln!(
                        "[PRELOAD] Download ended short at {} of {}, not staging",
                        format_bytes(buffer.written()),
                        format_bytes(head_target)
                    ),
                }
                return Ok(StageOutcome::Ended);
            }
            HeadStatus::Filling => {}
        }
        if cancel.is_cancelled() {
            return Ok(StageOutcome::Superseded);
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            // Staging a buffer whose head has not arrived hands `arm_crossfade` a probe
            // that reads past what exists, on the player thread, for up to thirty seconds
            // of frozen transport. Nothing staged means a hard cut, the fallback this
            // feature already has. The download is stopped rather than left to finish:
            // uncapped, it would accumulate the whole track and compete for bandwidth with
            // the one being listened to, and none of it is recoverable anyway.
            // And the slot has to go back, because it was published before this wait. A
            // buffer left standing after its download was stopped is worse than none: a load
            // would adopt it and wait on bytes that can no longer come. `next` survives: the
            // track is still the one after this, the completion path just loads it the
            // ordinary way, which is the hard cut this feature already falls back to.
            preload_state().abandon(attempt, &cancel);
            crate::vprintln!(
                "[PRELOAD] Head did not arrive in {}ms ({} of {}), not staging",
                HEAD_WAIT_TIMEOUT_MS,
                format_bytes(buffer.written()),
                format_bytes(head_target)
            );
            return Ok(StageOutcome::HeadTimedOut);
        }
        let _ = tokio::time::timeout(left, buffer.notified()).await;
    }

    crate::vprintln!(
        "[PRELOAD] Staged streaming ({} of {} after {}ms)",
        format_bytes(buffer.written()),
        format_bytes(total_len),
        HEAD_WAIT_TIMEOUT_MS.saturating_sub(
            deadline
                .saturating_duration_since(std::time::Instant::now())
                .as_millis() as u64
        )
    );
    Ok(StageOutcome::Staged)
}

/// Claim the slot for `track` and start staging it. Synchronous: the claim lands in the order the
/// page sent it, and only the fetch runs, on `rt` (the IPC thread has no runtime of its own).
pub fn start_preload(rt: &tokio::runtime::Handle, track: TrackInfo, governor: GovernorHandle) {
    // Asking twice for the same track is a no-op, not a restart. The one producer re-enters
    // itself: the SDK's `next()` clears its re-entrancy flag through a call that never
    // suspends, awaits it anyway, and resumes without revalidating. A second call landing in
    // that window reads the flag as clear, skips the cancel it would otherwise send us, and
    // preloads again while the first is outstanding. Restarting would cancel the first
    // download and begin from zero, throwing away the head start already bought.
    //
    // The check, the disposal of whatever it supersedes, and the claim are ONE critical
    // section. Split into three, two concurrent callers each pass the check before either
    // writes, and the surviving handles can name a different track than the record does, which
    // is how cancel-on-skip stops reaching the download it means to.
    //
    // Stamped with the load this "next" answers to, read here rather than passed in: the
    // renderer names the track off its own queue, whose load is whatever is current then.
    let Some(attempt) = preload_state().claim(&track, crate::player::current_gen()) else {
        return;
    };

    let handle = rt.spawn(async move {
        if track.url.is_empty() {
            return;
        }

        // try_cache_hit serves a cached track before the preload is consulted; fetching
        // it would spend network and a staged copy on bytes nothing reads. next_track
        // stays set: the ordinary load path serves this one from disk.
        let already_cached = crate::state::AUDIO_CACHE.lock().ok().is_some_and(|c| {
            c.lookup_path(crate::player::canonical_track_id(&track.url))
                .is_some()
        });
        if already_cached {
            crate::vprintln!("[PRELOAD] Next track is already cached, skipping fetch");
            return;
        }

        crate::vprintln!("[PRELOAD] Starting preload for next track");
        if let Err(e) = stage_streaming(&track, attempt, &governor).await {
            crate::vprintln!("[PRELOAD] Failed: {}", e);
        }
    });

    preload_state().install_task(attempt, handle);
}

/// Drop the staged record and stop everything feeding it. Synchronous, for the same order.
pub fn cancel_preload() {
    preload_state().reset();
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/preload/stage.rs"]
mod tests;
