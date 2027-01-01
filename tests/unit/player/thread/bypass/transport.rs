//! Tests for `src/player/thread/bypass/transport.rs`, attached to it by `#[path]`.

use crate::player::exclusive::ExclusiveEvent;
use crate::player::thread::bypass::fixture::engage_exclusive;
use crate::player::thread::harness::{harness, last_state, load_req};
use crate::player::{PlaybackState, PlayerEvent};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};

#[test]
fn a_seek_with_no_live_asio_decoder_is_queued_against_the_current_track() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.has_track = false;

    h.player.handle_seek(30.0);

    assert_eq!(
        h.player.user_seek_override,
        Some(("track-1".to_string(), 30.0))
    );
    assert_eq!(
        h.player.take_user_seek_override(),
        Some(30.0),
        "the stream start reads the position back out from under the tag"
    );
}

/// A decode failure drops the track identity before the SDK's recovery reload: an untagged seek
/// queued there would reach whichever track loads next. Dropping it is the deliberate half; the
/// silence was not, and nothing will ever make the target the transport already took come true.
#[test]
fn a_dropped_queued_seek_still_answers_with_the_backend_position() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.has_track = false;
    h.player.current_track_id = None;
    h.player.asio.last_pos = Some(12.5);

    h.player.handle_seek(30.0);

    assert!(
        h.player.user_seek_override.is_none(),
        "the answer replaces the silence, not the drop: an untagged seek is still discarded"
    );
    let positions: Vec<f64> = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            PlayerEvent::TimeUpdate(t, _) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        vec![12.5],
        "the transport hears where the backend stands, not a target it will never reach"
    );
}

/// A bypass seek outside the seek protocol gets no pin and no announcement: the render's
/// pre-seek position walks the bar back, and the frontend has to guess.
#[test]
fn a_bypass_seek_pins_and_announces_only_once_dispatched() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;

    // No decoder to receive it: announcing would pin a target that can never converge.
    h.player.handle_seek(30.0);
    assert!(
        !h.player.seeking,
        "a seek nobody received must not pin the UI"
    );
    assert_eq!(h.player.seek_target, None);
    assert_eq!(
        last_state(&h.events),
        None,
        "nothing dispatched means no settle is owed"
    );

    let (tx, rx) = mpsc::channel();
    h.player.exclusive.seek_tx = Some(tx);
    h.player.handle_seek(45.0);

    assert_eq!(rx.try_recv().ok().map(|r| r.secs), Some(45.0));
    assert!(h.player.seeking);
    assert_eq!(h.player.seek_target, Some(45.0));
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Seeking),
        "a dispatched seek is announced; its settle then has something to close"
    );
}

/// The bypass paths returned from `handle_load` without announcing anything, where the shared
/// path announces `Ready`. The frontend kept its last `active` and ran its own clock through a
/// device open that costs seconds on a rate-locked interface, then the bar snapped back.
#[tokio::test]
async fn a_bypass_load_announces_that_nothing_plays_yet() {
    // Same reason as its siblings: the generation sampled below has to still be current when
    // `handle_load` re-reads it, or the branch under test is never reached at all.
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    // A handle with no render thread behind it: nothing answers for the device. That is the
    // window under test: the device is not open, and nothing downstream can speak for it.
    let _ends = engage_exclusive(&mut h);

    let delivered = h.player.handle_load(load_req(1, "track-1"), false);

    assert!(delivered, "the exclusive branch owns this load");
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Ready),
        "a track whose device has not opened yet must not read as playing"
    );
}

/// A park takes the handle, and the switch behind it starts the track at the queued position. A
/// Play landing in that window must not tell the page that position: no decoder has taken it.
#[test]
fn a_play_during_an_asio_park_leaves_the_position_to_the_switch() {
    let mut h = harness();
    h.player.is_asio_mode = true;

    h.player.pending_device_switch = Some(("default".into(), crate::player::OutputMode::Shared));
    h.player.asio.last_pos = Some(37.5);
    h.player.pending_resume_seek = Some(120.0);
    h.player.is_playing = false;

    h.player.handle_play();

    let positions: Vec<f64> = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            PlayerEvent::TimeUpdate(t, _) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        Vec::<f64>::new(),
        "announcing 120.0 would report a position no decoder holds yet"
    );
    assert_eq!(h.player.asio.last_pos, Some(37.5));
    assert_eq!(
        h.player.take_start_position(),
        Some(120.0),
        "the switch starts the track there"
    );
    assert!(h.player.is_playing);
}

/// The exclusive render survives a release, and a stream it was still opening can report after
/// it: a startup failure skips the track, a completion lands after the Stopped. After a release
/// neither may be heard, and the decoder must be stopped.
#[test]
fn a_released_exclusive_stream_says_nothing_after_the_release() {
    use crate::player::packet_failure::PacketFailure;
    let mut h = harness();
    // Held open: the release still sends the render its ReleaseDevice.
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let decoder = Arc::new(AtomicBool::new(false));
    h.player.exclusive.cancel = Some(decoder.clone());
    h.player.exclusive.stream_id = Some(7);

    h.player.handle_release(5);

    assert!(
        decoder.load(Relaxed),
        "the released stream's decoder runs on"
    );

    exclusive_events
        .send(ExclusiveEvent::StartupFailed {
            stream_id: 7,
            error: "probe failed".to_string(),
            cause: PacketFailure::Source,
        })
        .unwrap();
    exclusive_events.send(ExclusiveEvent::Completed(7)).unwrap();
    h.player.poll_exclusive_events();

    let events = h.events.lock().unwrap();
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            PlayerEvent::MediaError { .. }
                | PlayerEvent::NetworkLost { .. }
                | PlayerEvent::StateChange(PlaybackState::Completed, _)
        )),
        "the released stream spoke after the release: {events:?}"
    );
}

/// A device that refuses after a Pause never says `paused`: the media keys would keep pausing.
#[test]
fn a_pause_taken_while_the_device_opens_is_told() {
    for (live, told) in [(false, 1), (true, 0)] {
        let mut h = harness();
        let _ends = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.backend_live = live;

        h.player.handle_pause();

        let events = h.events.lock().unwrap();
        let paused =
            |ev: &&PlayerEvent| matches!(ev, PlayerEvent::StateChange(PlaybackState::Paused, _));
        assert_eq!(events.iter().filter(paused).count(), told, "live {live}");
    }
}
