//! Tests for `src/player/thread/bypass/events.rs`, attached to it by `#[path]`.

#[cfg(target_os = "windows")]
use crate::player::asio::host::{AsioEvent, AsioHandle};
use crate::player::exclusive::ExclusiveEvent;
#[cfg(target_os = "windows")]
use crate::player::exclusive::ExclusiveHandle;
use crate::player::thread::bypass::Bypass;
#[cfg(target_os = "windows")]
use crate::player::thread::bypass::fixture::asio_harness;
use crate::player::thread::bypass::fixture::{NO_SUCH_DEVICE_A, engage_exclusive, state_stamps};
use crate::player::thread::harness::{harness, last_state, load_req};
use crate::player::thread::wav_fixture::wav_s16_mono;
use crate::player::{DeviceErrorKind, PlaybackState, PlayerEvent};
use crate::state::current_track_fixture::CurrentTrackSlot;

/// `LoadStarted` lands the moment a load begins, its `Load` only once the fetch resolves, and
/// the pause debounce can elapse between the two. Firing there hands back a device the load is
/// about to reopen and vacates the track slot that load is still filling.
#[test]
fn a_release_deadline_waits_for_an_in_flight_load() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.is_playing = false;
    h.player.exclusive.release_at =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    h.player.loading_gen = Some(1);

    h.player.poll_exclusive_events();

    assert!(
        h.player.exclusive.release_at.is_some(),
        "an elapsed deadline is the load's to cancel, never this poll's"
    );
    assert!(
        h.player.has_track,
        "a load in flight still owns the track slot it is filling"
    );

    // The other half of the guard: the same elapsed deadline must still fire once no load is
    // pending. Without this the test would pass just as well against a site that never releases.
    h.player.loading_gen = None;
    h.player.poll_exclusive_events();

    assert!(h.player.exclusive.release_at.is_none());
    assert!(!h.player.has_track);
}

/// The release un-adopts the stream, so the decoder's answer to a seek still in flight dies on
/// the stream identity and never lifts the pin. Left standing it outlives the track: the bar
/// stays frozen at the target and resume writes stay suppressed.
#[test]
fn a_release_settles_the_seek_it_strands() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.is_playing = false;
    h.player.idle_state = PlaybackState::Paused;
    h.player.seeking = true;
    h.player.seek_target = Some(150.0);
    h.player.seek_wall_start = Some(std::time::Instant::now());
    h.player.exclusive.release_at =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));

    h.player.poll_exclusive_events();

    assert!(
        !h.player.seeking,
        "nothing survives the release to answer that seek"
    );
    assert_eq!(h.player.seek_target, None);
    assert!(h.player.seek_wall_start.is_none());
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Paused),
        "handle_seek announced Seeking and its end is owed, release or not"
    );
    assert!(
        h.events.lock().unwrap().iter().any(|ev| matches!(
            ev,
            PlayerEvent::TimeUpdate(t, _) if (*t - 150.0).abs() < f64::EPSILON
        )),
        "played_position_secs still reads pre-seek, so dropping the target walks the bar back"
    );
}

/// No render thread owns the refused stream: late events must name no one.
#[test]
fn an_exclusive_refusal_drops_the_adoption_it_recovers_from() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.exclusive.stream_id = Some(7);

    h.player
        .rearm_shared(Bypass::Exclusive, DeviceErrorKind::Locked);

    assert!(
        h.player.exclusive.stream_id.is_none(),
        "the refused stream is still the one events are judged against"
    );
}

/// The mirror image, pinned deliberately rather than left to look like an oversight. No ASIO
/// refusal ends the control thread, so a stream adopted after one can be genuinely live; clearing
/// the id here would make its `SeekSettled` fail `seek_ack_is_current` and the seek would never
/// settle for the listener.
#[cfg(target_os = "windows")]
#[test]
fn an_asio_refusal_keeps_an_adoption_that_may_still_be_live() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.asio.stream_id = Some(7);

    h.player
        .rearm_shared(Bypass::Asio, DeviceErrorKind::AsioInitFailed);

    assert_eq!(
        h.player.asio.stream_id,
        Some(7),
        "the ASIO control thread survives its refusals; a newer stream may already be adopted"
    );
}

/// A backend falling back to shared with neither held bytes nor a source to load must end it, or
/// the page, the OS controls and a phone stay on "playing". The end names the product and the
/// device failure, and settles the SDK's load only when its length was never announced (a 0
/// mid-play overwrites the length the OS controls show). A backend that held no track says nothing.
#[test]
fn a_fallback_with_nothing_to_re_arm_ends_the_track_it_held() {
    let kind = DeviceErrorKind::Locked;
    for (had_track, announced) in [(true, true), (true, false), (false, false)] {
        let mut h = harness();
        let _slot = CurrentTrackSlot::clear();
        h.player.has_track = had_track;
        h.player.duration_announced = announced;
        h.player.current_product_id = Some("42".to_string());
        h.player.current_seq = 9;

        h.player.rearm_shared(Bypass::Exclusive, kind);

        let events = h.events.lock().unwrap();
        if !had_track {
            assert!(events.is_empty(), "no track, nothing to end");
            continue;
        }
        let named = |ev: &PlayerEvent| {
            matches!(ev, PlayerEvent::MediaError { seq: 9, product_id: Some(p), cause: Some(c), .. }
                if p == "42" && *c == kind)
        };
        let ended =
            |ev: &PlayerEvent| matches!(ev, PlayerEvent::StateChange(PlaybackState::Stopped, 9));
        let settled = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(d, 9, Some(p)) if *d == 0.0 && p == "42");
        let in_order = match events.as_slice() {
            [error, state] if announced => named(error) && ended(state),
            [error, length, state] if !announced => named(error) && settled(length) && ended(state),
            _ => false,
        };
        assert!(
            in_order,
            "announced {announced}: wanted the error, the length owed, then the end; got {events:?}"
        );
        assert_eq!(h.player.idle_state, PlaybackState::Stopped);
        assert!(h.player.current_track_id.is_none());
    }
}

/// Track A's stream is paused by the skip that loads B, and the backend reports it only once
/// the stop and reset of a dirty endpoint are done, after B has loaded and moved the seq. Under
/// B's seq the Connect receiver hears it as B's own.
#[tokio::test]
async fn a_retired_bypass_streams_pause_keeps_the_seq_of_its_load() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    let _ = h.player.handle_load(load_req(2, "track-2"), false);
    h.events.lock().unwrap().clear();

    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Paused,
        })
        .unwrap();
    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 2,
            state: PlaybackState::Active,
        })
        .unwrap();
    h.player.poll_exclusive_events();

    assert_eq!(
        state_stamps(&h.events),
        vec![(PlaybackState::Paused, 1), (PlaybackState::Active, 2)],
        "A's pause is B's, or B's own state lost its seq"
    );
}

/// A stop says `stopped` alone. The backend's ack of the pause the stop sends it lands after that,
/// and would leave the page and the SDK on `paused` for a track just reset.
#[tokio::test]
async fn a_stopped_bypass_streams_pause_ack_stays_off_the_page() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    h.player.handle_stop(3);
    h.events.lock().unwrap().clear();

    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Paused,
        })
        .unwrap();
    h.player.poll_exclusive_events();

    assert!(
        state_stamps(&h.events).is_empty(),
        "the stop's own pause ack reached the page after its `stopped`"
    );
}

/// A stop keeps the pipeline for a same-track re-assert; the resume that follows it is
/// answered by the very stream the stop left in place. The SDK drops anything below the newest
/// seq it has heard, the stop's included: stamped with the load's, that `active` would never
/// reach it.
#[cfg(target_os = "windows")]
#[tokio::test]
async fn a_stop_leaves_the_stream_it_keeps_answering_under_the_newest_seq() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let (mut h, asio_events, _cancel) = asio_harness(0);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    h.player.handle_stop(3);
    // The resume the backend's `active` answers.
    h.player.handle_play();
    h.events.lock().unwrap().clear();

    asio_events
        .send(AsioEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Active,
        })
        .unwrap();
    h.player.poll_asio_events();

    assert_eq!(
        state_stamps(&h.events),
        vec![(PlaybackState::Active, 3)],
        "a resume after a stop travelled under the seq the SDK already moved past"
    );
}

/// A device held with nothing playing silences every other application. It stays with a load in
/// flight, and with a stream still opening, which owes the page the length `load()` awaits.
#[cfg(target_os = "windows")]
#[test]
fn a_device_held_with_nothing_playing_arms_its_release() {
    for asio in [false, true] {
        for (loading, has_track, announced, armed) in [
            (None, true, true, true),
            (Some(1), true, true, false),
            (None, true, false, false),
            // It failed before its length: nothing is owed, and the device comes back.
            (None, false, false, true),
        ] {
            let mut h = harness();
            h.player.is_playing = false;
            h.player.loading_gen = loading;
            h.player.has_track = has_track;
            h.player.duration_announced = announced;
            let (asio_handle, _driver_events, _driver_cmds) = AsioHandle::for_test();
            let (exclusive_handle, _events, _commands) = ExclusiveHandle::for_test();
            let got = if asio {
                h.player.is_asio_mode = true;
                h.player.asio_handle = Some(asio_handle);
                h.player.poll_asio_events();
                h.player.asio.release_at.is_some()
            } else {
                h.player.is_exclusive_mode = true;
                h.player.exclusive_handle = Some(exclusive_handle);
                h.player.exclusive.stream_id = Some(7);
                h.player.poll_exclusive_events();
                h.player.exclusive.release_at.is_some()
            };
            assert_eq!(
                got, armed,
                "asio {asio}, loading {loading:?}, held {has_track}, announced {announced}"
            );
        }
    }
}

/// The page's load awaits a length. A DASH track that exclusive refuses before sending one goes
/// to shared, where the length is read from the bytes in memory. Refused there too, the device was
/// not ready: the track is not marked as one exclusive cannot play.
#[test]
fn a_dash_track_exclusive_refuses_goes_to_shared_with_its_length() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let wav = wav_s16_mono(8_000, &[0; 4_000]);
    h.player.current_buffer = Some(crate::player::buffer::RamBuffer::from_complete(wav));
    h.player.is_exclusive_mode = true;
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    h.player.duration_announced = false;
    h.player.exclusive.skip_track = h.player.current_track_id.clone();

    let refusal = DeviceErrorKind::ExclusiveFormatUnsupported;
    h.player.fall_back(Bypass::Exclusive, refusal);
    assert_eq!(h.player.exclusive.skip_track, None);

    let events = h.events.lock().unwrap();
    let length = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(d, ..) if *d == 0.5);
    assert!(events.iter().any(length), "{events:?}");
    let ended = |ev: &PlayerEvent| matches!(ev, PlayerEvent::MediaError { .. });
    assert!(!events.iter().any(ended), "{events:?}");
    // The shared open, which this device refuses too.
    let tried =
        |ev: &PlayerEvent| matches!(ev, PlayerEvent::DeviceError(DeviceErrorKind::Disconnected));
    assert!(events.iter().any(tried), "{events:?}");
}

/// The page still shows its mode after one refused track, and picks nothing again.
#[tokio::test]
async fn the_next_load_takes_back_the_output_that_refused_a_track() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let (events, _commands) = engage_exclusive(&mut h);
    h.player.exclusive.stream_id = Some(7);
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    let refused = ExclusiveEvent::FormatUnsupported { stream_id: 7 };
    events.send(refused).unwrap();
    h.player.poll_exclusive_events();
    assert!(!h.player.is_exclusive_mode);

    let _ = h.player.handle_load(load_req(1, "track-2"), false);

    assert!(h.player.is_exclusive_mode);
}

/// The SDK must not take a replaced track's length for that of the load it awaits.
#[test]
fn the_length_of_a_replaced_track_is_told_as_held() {
    let mut h = harness();
    h.player.buffer_load_gen = Some(1);
    h.player.loading_gen = Some(9);

    h.player.announce_length(12.0);

    let events = h.events.lock().unwrap();
    assert!(
        matches!(events.as_slice(), [PlayerEvent::HeldDuration(d, ..)] if *d == 12.0),
        "{events:?}"
    );
}
