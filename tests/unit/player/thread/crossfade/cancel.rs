//! Tests for `src/player/thread/crossfade/cancel.rs`, attached to it by `#[path]`.

use super::IncomingFailure;
use crate::player::thread::DecodeCommand;
use crate::player::thread::crossfade::tests::{SIX_SECONDS, arm_for_promotion};
use crate::player::thread::harness::{fault_flag, harness};
use crate::player::{PlaybackState, PlayerEvent};
use crate::state::current_track_fixture::CurrentTrackSlot;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};

/// Arming is not the transition. A skip, a seek, a device switch or the incoming decoder failing
/// all cancel a fade, and the outgoing track then plays to its real end, where the completion
/// path looks for the staged next track: consumed at arm time it was already gone, and playback
/// stopped dead with the queue intact. It is spent at promotion instead.
///
/// This pins the second half only. That the ARMING no longer spends it cannot be driven from
/// here, `arm_crossfade` needing a real staged preload and an open device.
#[tokio::test]
async fn a_cancelled_fade_leaves_the_next_track_staged_and_a_promotion_spends_it() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    let staged = crate::state::TrackInfo {
        url: "https://example.invalid/incoming".to_string(),
        key: String::new(),
        format: "flac".to_string(),
        product_id: Some("incoming-product".to_string()),
        gains: crate::player::normalization::TrackGains::UNITY,
    };
    crate::audio::preload::PRELOAD_STATE
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .stage_for_test(staged.clone());

    h.player.cancel_crossfade();

    assert!(
        crate::audio::preload::PRELOAD_STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_next()
            .is_some(),
        "a cancelled fade took the queue's next track with it: the hard cut has nothing to advance to"
    );

    // The same fade, this time carried to its promotion.
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    h.player.promote_crossfade(SIX_SECONDS);

    assert!(
        crate::audio::preload::PRELOAD_STATE
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .staged_next()
            .is_none(),
        "the promoted track is current now, so its staged record must be spent"
    );
}

/// A fade the callback has already finished cannot be cancelled. It swaps its consumer and
/// stamps `done` inside one audio tick, and the player thread reads that stamp in its poll,
/// which runs AFTER the commands of the same pass. A stop, a seek or a skip landing in that
/// window retired the incoming decoder feeding the ring the device had just been handed:
/// silence with no producer left, no watchdog behind it, and a UI still naming the outgoing
/// track. The helper stands in for the callback: it holds the offer guard, publishes `done`,
/// and only then releases.
#[test]
fn a_teardown_waits_out_a_swap_in_progress_and_promotes_it() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let (incoming_cmds, _incoming_events) = arm_for_promotion(&mut h, 246.0);
    let link = crate::player::thread::output::CrossfadeLink {
        attach: Arc::new(Mutex::new(None)),
        cancel: Arc::new(AtomicBool::new(false)),
        out_eof: Arc::new(AtomicBool::new(false)),
        done: Arc::new(std::sync::atomic::AtomicU64::new(0)),
    };
    h.player.cpal_xfade = Some(link.clone());

    let (held_tx, held_rx) = std::sync::mpsc::channel();
    let swapper = std::thread::spawn(move || {
        let _guard = link.attach.lock().unwrap();
        held_tx.send(()).unwrap();
        // Long enough for a teardown reading outside the guard to read first, which is how this
        // catches one. Under the guard the order is fixed however long this waits.
        std::thread::sleep(std::time::Duration::from_millis(50));
        link.done.store(
            crate::player::thread::output::pack_xfade_done(1, SIX_SECONDS),
            std::sync::atomic::Ordering::Release,
        );
    });
    held_rx.recv().unwrap();

    h.player.cancel_crossfade();
    swapper.join().unwrap();

    let events = h.events.lock().unwrap();
    assert!(
        events
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::CrossfadePromoted(..))),
        "a swap in progress must promote, not cancel, got {events:?}"
    );
    assert!(
        !incoming_cmds
            .try_iter()
            .any(|cmd| matches!(cmd, DecodeCommand::Stop)),
        "the decoder feeding the promoted ring was stopped"
    );
}

/// What the callback leaves behind when it completes a fade on its own clock.
fn finished_fade_link() -> crate::player::thread::output::CrossfadeLink {
    crate::player::thread::output::CrossfadeLink {
        attach: Arc::new(Mutex::new(None)),
        cancel: Arc::new(AtomicBool::new(false)),
        out_eof: Arc::new(AtomicBool::new(false)),
        done: Arc::new(std::sync::atomic::AtomicU64::new(
            crate::player::thread::output::pack_xfade_done(1, SIX_SECONDS),
        )),
    }
}

/// The listener changing their mind and the incoming track dying are two different
/// cancellations, and a fade the callback has already finished is where they part. The promotion
/// is forced either way, but here the track promoted is the one whose decode thread has just
/// returned. Nothing else can ever report it: `Finished` never comes from a thread that exited,
/// and the drain the completion path waits on never arrives. Left unsettled, the UI names that
/// track Active over permanent silence, with no error and no skip.
#[test]
fn a_promoted_fade_settles_the_incoming_track_that_died() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    h.player.cpal_xfade = Some(finished_fade_link());

    let must_settle = h
        .player
        .cancel_crossfade_after_incoming_failure(IncomingFailure::NetworkStalled);

    assert!(
        must_settle,
        "the fade promoted the track that just died, so the caller has to settle it"
    );
    assert!(
        h.player.decode_cmd_tx.is_none(),
        "the channel behind the promoted track is dead: left Some, a later seek arms a guard nothing can clear"
    );
    assert!(
        h.player
            .committed_track
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .is_none(),
        "a committed track names a decoder that has exited"
    );
    {
        let events = h.events.lock().unwrap();
        assert!(
            events.iter().any(|ev| matches!(
                ev,
                PlayerEvent::NetworkLost {
                    announced: true,
                    ..
                }
            )),
            "a stalled incoming track that got promoted must still report the loss, as one after \
             its load resolved, got {events:?}"
        );
    }

    // The same forced promotion, reached by a listener changing their mind instead. The
    // staged bytes are good: there is nothing to settle and nothing to report.
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    h.player.cpal_xfade = Some(finished_fade_link());

    h.player.cancel_crossfade();

    let events = h.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::NetworkLost { .. })),
        "a skip is not a failure: promoting for one must report nothing, got {events:?}"
    );
}

/// A lost output takes the stream the fade was mixing on. Left pending, the fade holds the
/// track's end for a promotion no callback will ever make, and the queue stops there.
#[test]
fn a_lost_output_cancels_the_fade_it_carried() {
    use crate::player::thread::output::{STREAM_ERR_DEFAULT_GONE, STREAM_ERR_DEVICE_LOST};
    let _slot = CurrentTrackSlot::clear();
    for (fault, default_present) in [
        (STREAM_ERR_DEVICE_LOST, (|| false) as fn() -> bool),
        (STREAM_ERR_DEFAULT_GONE, || true),
    ] {
        let mut h = harness();
        let (incoming, _incoming_events) = arm_for_promotion(&mut h, 246.0);
        // The harness holds no buffer and the device is named and absent: nothing opens one.
        h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());
        h.player.output_is_default = false;
        h.player.default_output_present = default_present;
        h.player.cpal_stream_error = fault_flag(fault);

        h.player.poll_playback();

        assert!(
            h.player.pending_crossfade.is_none(),
            "fault {fault}: the fade outlived its stream"
        );
        assert!(
            incoming
                .try_iter()
                .any(|c| matches!(c, DecodeCommand::Stop)),
            "fault {fault}: the incoming decoder was left running"
        );
    }
}

/// A fade the callback already finished is the track the listener hears: the loss promotes it
/// first, or its `active` lands after the loss's `paused` and names a paused track playing.
#[test]
fn a_lost_output_promotes_a_finished_fade_before_it_pauses() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let _incoming_cmds = arm_for_promotion(&mut h, 246.0);
    h.player.cpal_xfade = Some(finished_fade_link());
    h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());
    h.player.output_is_default = false;
    h.player.cpal_stream_error = fault_flag(crate::player::thread::output::STREAM_ERR_DEVICE_LOST);

    h.player.poll_playback();

    let events = h.events.lock().unwrap();
    let promoted = events
        .iter()
        .position(|e| matches!(e, PlayerEvent::CrossfadePromoted(..)));
    let paused = events
        .iter()
        .position(|e| matches!(e, PlayerEvent::StateChange(PlaybackState::Paused, _)));
    assert!(
        promoted.is_some() && promoted < paused,
        "the promotion did not come before the pause: {events:?}"
    );
}
