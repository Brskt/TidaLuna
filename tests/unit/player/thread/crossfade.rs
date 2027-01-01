//! Tests for `src/player/thread/crossfade/mod.rs`, attached to it by `#[path]`. The player under
//! test comes from the `harness` fixture the sidecars of `thread/` share.

use super::CrossfadeState;
use crate::player::thread::harness::{Harness, harness, held_count};
use crate::player::thread::{DecodeCommand, DecodeEvent};
use crate::player::{LoadRequest, PlaybackState, PlayerEvent, ResumePolicy};
use crate::state::current_track_fixture::CurrentTrackSlot;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::mpsc;

/// What the incoming track has played at a promotion, in samples.
pub(super) const SIX_SECONDS: u64 = 44_100 * 2 * 6;

/// A player mid-fade: the outgoing track is playing and the incoming one is armed.
/// The returned pair keeps the incoming decoder's two channels alive: a hung-up event channel
/// reads as the decoder's death.
pub(super) fn arm_for_promotion(
    h: &mut Harness,
    incoming_secs: f64,
) -> (mpsc::Receiver<DecodeCommand>, mpsc::Sender<DecodeEvent>) {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    h.player.current_duration = 200.0;
    h.player.sample_rate = 44_100;
    h.player.channels = 2;
    // Where the outgoing track had got to: a large cumulative count, which is
    // exactly what must NOT become the incoming track's position.
    h.player.played_samples.store(44_100 * 2 * 195, Relaxed);
    h.player.pending_crossfade = Some(CrossfadeState {
        cmd_tx,
        event_rx,
        handle: None,
        reader_cancel: Arc::new(AtomicBool::new(false)),
        decoded: Arc::new(std::sync::atomic::AtomicU64::new(0)),
        next: crate::state::RetainedTrack {
            track: crate::state::TrackInfo {
                url: "https://example.invalid/incoming".to_string(),
                key: String::new(),
                format: "flac".to_string(),
                product_id: Some("incoming-product".to_string()),
                gains: crate::player::normalization::TrackGains::UNITY,
            },
            load_gen: crate::player::current_gen(),
        },
        // What `arm_crossfade` reads before validating the staged record.
        armed_over: crate::state::CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publication(),
        buffer: crate::player::buffer::RamBuffer::from_complete(vec![0u8; 64]),
        cached: None,
        duration: incoming_secs,
        media_format: None,
        incoming_finished: false,
        name_revoked: Arc::new(AtomicBool::new(false)),
    });
    (cmd_rx, event_tx)
}

/// A Load the generation gate discards must leave a live fade alone. Tearing it down first
/// retracts the attach slot and stops the incoming decoder, and nothing legitimate follows to
/// justify it: a generation can be minted and then die to an HTTP error (`ctx.fail_load`), and
/// `LoadFailed` does not cancel a fade. The discarded Load is then the sole cause of the loss,
/// and the outgoing gain snaps back mid-ramp.
#[tokio::test]
async fn a_stale_load_leaves_a_live_fade_armed() {
    // Held for the reason its siblings state: `handle_load` reads the process-wide generation.
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);

    // A generation already retired. Mints only move the counter forward; this one stays
    // stale whatever else the suite does between here and the gate.
    let superseded = crate::player::current_gen().wrapping_sub(1);

    let delivered = h.player.handle_load(
        LoadRequest {
            buffer: crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
            load_gen: superseded,
            seq: 11,
            track_id: "track-superseded".to_string(),
            product_id: Some("superseded-product".to_string()),
            resume_policy: ResumePolicy::Restart,
            load_start: std::time::Instant::now(),
            cached: Some(crate::player::cache::Generation::NONE),
            format: "flac".to_string(),
            gains: crate::player::normalization::TrackGains::UNITY,
        },
        false,
    );

    assert!(!delivered, "a stale Load must not deliver a track");
    assert!(
        h.player.pending_crossfade.is_some(),
        "a Load the gate discards tore the fade down on its way out"
    );
}

/// Arming polls four times a second for the tail of every track, each tick asking the cache
/// whether the next track is on disk. That mutex's holders (a store's row, a step of an eviction
/// or a Clear) can stall behind the disk: waiting here parks the control thread as long.
#[test]
fn a_busy_cache_never_parks_the_arming_tick() {
    let h = harness();
    let track = crate::state::TrackInfo {
        url: "https://example.invalid/cached.flac".to_string(),
        key: String::new(),
        format: "flac".to_string(),
        product_id: None,
        gains: crate::player::normalization::TrackGains::UNITY,
    };

    // What a wipe looks like from here: the mutex held by someone else for a while.
    let (locked_tx, locked_rx) = mpsc::channel();
    let wiper = std::thread::spawn(move || {
        let _held = crate::state::AUDIO_CACHE
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        locked_tx.send(()).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(400));
    });
    locked_rx.recv().unwrap();

    let asked_at = std::time::Instant::now();
    let answer = h.player.read_cached_track(&track);
    let waited = asked_at.elapsed();

    assert!(
        answer.is_none(),
        "a busy cache has not answered, and anything but a miss here would be a guess"
    );
    assert!(
        waited < std::time::Duration::from_millis(100),
        "the arming tick waited {waited:?} on the wipe: that is the transport frozen"
    );
    wiper.join().unwrap();
}

/// The outgoing counter stopped 2.0s short of the end while a fade was running, the drain check
/// read that as a finished track, and the teardown dropped the cpal stream BOTH tracks played
/// through. The counter cannot describe a fade (`fade_pos` advances on the callback's clock,
/// `played_samples` only on what the outgoing ring supplied): a fade is left to its own promotion.
#[test]
fn a_stalled_counter_does_not_complete_a_track_that_is_still_fading() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    // The outgoing decoder has finished and the counter has stopped moving: exactly
    // the state the drain check completes a track on.
    h.player.pending_complete = true;
    let played = h.player.played_samples.load(Relaxed);
    held_count(&mut h.player, played);

    h.player.poll_playback();

    assert!(
        h.player.pending_crossfade.is_some(),
        "the fade was torn down by the outgoing track's counter"
    );
    assert!(h.player.has_track, "the pipeline was dismantled mid-fade");
    let events = h.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::StateChange(PlaybackState::Completed, _))),
        "the track was announced completed while its fade was still running: {events:?}"
    );
}
