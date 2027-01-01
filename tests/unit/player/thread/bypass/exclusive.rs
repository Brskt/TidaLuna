//! Tests for `src/player/thread/bypass/exclusive.rs`, attached to it by `#[path]`.

use crate::player::exclusive::{
    EndpointFailure, ExclusiveCommand, ExclusiveEvent, ExclusiveHandle,
};
use crate::player::thread::bypass::fixture::{
    NO_SUCH_DEVICE_A, ReplayableTrack, engage_exclusive, hold_a_landed_track, state_stamps,
};
use crate::player::thread::harness::{Harness, harness, load_req, load_req_of};
use crate::player::thread::wav_fixture::wav_s16_mono;
use crate::player::{DeviceErrorKind, PlaybackState, PlayerEvent, ResumePolicy};

#[tokio::test]
async fn an_exclusive_stream_is_opened_under_the_seq_of_the_load_that_spawned_it() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (_events, commands) = engage_exclusive(&mut h);
    let wav = wav_s16_mono(44_100, &[1, 2, 3, 4]);
    let _ = h.player.handle_load(
        load_req_of(
            crate::player::buffer::RamBuffer::from_complete(wav),
            7,
            "track-7",
        ),
        false,
    );

    match commands.recv() {
        Ok(ExclusiveCommand::StartStream(start)) => assert_eq!(start.opened_under, 7),
        _ => panic!("the decoder's first word was not the StartStream of the load"),
    }
}

/// By itself, TIDAL picks a device that comes back, a moment before that device can open: only a
/// Play may open it, or speak of it. The track then starts where the loss or a later seek left it,
/// and a seek that no decoder would take moves nothing.
#[test]
fn a_device_picked_again_after_its_loss_opens_at_the_next_play() {
    use crate::player::OutputMode::{Exclusive, Shared};
    // (seeks, made before the pick, then a Play that finds no output) -> where the track starts
    let cases: [(&[f64], bool, bool, f64); 4] = [
        (&[], false, false, 26.0),
        (&[120.0, 201.0], false, false, 120.0),
        (&[200.0], true, false, 26.0),
        (&[120.0], true, true, 120.0),
    ];
    for (seeks, sought_first, played_away, expected) in cases {
        let case = format!("seeks {seeks:?}, first {sought_first}, played away {played_away}");
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        h.player.current_duration = 200.0;
        let (events, _commands) = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.exclusive.last_pos = Some(26.0);
        let lost = EndpointFailure::Lost("unplugged".into());
        events.send(ExclusiveEvent::EndpointFailed(lost)).unwrap();
        h.player.poll_exclusive_events();
        assert!(!h.player.is_exclusive_mode, "{case}: on after the loss");
        h.player
            .handle_set_audio_device(NO_SUCH_DEVICE_A.to_string(), Shared);
        let seek = |h: &mut Harness| seeks.iter().for_each(|secs| h.player.handle_seek(*secs));
        if sought_first {
            seek(&mut h);
            h.player.handle_pause();
            let events = h.events.lock().unwrap();
            let shown = events.iter().rev().find_map(|ev| match ev {
                PlayerEvent::TimeUpdate(at, _) => Some(*at),
                _ => None,
            });
            assert_eq!(shown, Some(expected), "{case}");
        }
        if played_away {
            h.player.handle_play();
        }

        h.player
            .handle_set_audio_device(NO_SUCH_DEVICE_A.to_string(), Exclusive);
        assert_eq!(h.player.exclusive.stream_id, None, "{case}");
        // The device is still missing when the render looks it up.
        let (handle, events, _commands) = ExclusiveHandle::for_test();
        h.player.exclusive_handle = Some(handle);
        events
            .send(ExclusiveEvent::DeviceNotFound("gone".into()))
            .unwrap();
        drop(events);
        h.events.lock().unwrap().clear();
        h.player.poll_exclusive_events();
        assert!(
            h.events.lock().unwrap().is_empty(),
            "{case}: {:?}",
            h.events
        );

        if !sought_first {
            seek(&mut h);
        }
        h.player.handle_play();

        assert!(h.player.exclusive.stream_id.is_some(), "{case}");
        assert!(h.player.is_playing, "{case}");
        assert_eq!(h.player.exclusive.last_pos, Some(expected), "{case}");
    }
}

/// The refusals that wait for the next Play when nothing plays.
const REFUSALS: [&str; 4] = ["lookup", "open", "busy", "format"];

/// Picks exclusive with nothing playing, at 33 s, and has the engine refuse: only what that refusal
/// says is left in the events.
fn refuse_an_exclusive_pick(h: &mut Harness, refusal: &str) {
    h.player.is_playing = false;
    h.player.set_played_position(33.0);
    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );
    // Not `engage_exclusive`: the mode is the pick's to set.
    let (handle, events, _commands) = ExclusiveHandle::for_test();
    h.player.exclusive_handle = Some(handle);
    let refusal = match refusal {
        "lookup" => ExclusiveEvent::DeviceNotFound("gone".into()),
        "open" => ExclusiveEvent::EndpointFailed(EndpointFailure::GoneAtOpen("gone".into())),
        "busy" => ExclusiveEvent::DeviceLocked("busy".into()),
        _ => ExclusiveEvent::FormatUnsupported { stream_id: 7 },
    };
    events.send(refusal).unwrap();
    h.events.lock().unwrap().clear();
    h.player.poll_exclusive_events();
}

/// The page's load awaits a length, playing or not.
#[test]
fn a_pick_refused_before_the_length_answers_the_load() {
    for refusal in REFUSALS {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, false);

        refuse_an_exclusive_pick(&mut h, refusal);

        let events = h.events.lock().unwrap();
        let length = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(..));
        assert!(events.iter().any(length), "{refusal}: {events:?}");
    }
}

/// An exclusive pick with the track paused in shared, or ended. A refusal told there turns
/// exclusive off under a switch that still shows it, and TIDAL's answer loses the place.
#[test]
fn a_pick_refused_while_nothing_plays_waits_for_the_next_play() {
    for (refusal, ended) in REFUSALS
        .into_iter()
        .flat_map(|it| [(it, false), (it, true)])
    {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        if ended {
            h.player.has_track = false;
            h.player.current_track_id = None;
        }

        refuse_an_exclusive_pick(&mut h, refusal);

        let case = format!("{refusal}, ended {ended}");
        assert!(
            h.events.lock().unwrap().is_empty(),
            "{case}: {:?}",
            h.events
        );
        assert!(h.player.is_exclusive_mode, "{case}");
        assert!(
            h.player.exclusive_handle.is_none(),
            "{case}: dead engine kept"
        );
        assert_eq!(h.player.exclusive.stream_id, None, "{case}");
        if !ended {
            h.player.handle_play();
            assert!(h.player.exclusive.stream_id.is_some(), "{case}");
            assert_eq!(h.player.exclusive.last_pos, Some(33.0), "{case}");
        }
    }
}

/// No bypass output moves the shared counter: a track lost before its first report must not open
/// where the last shared track stood.
#[tokio::test]
async fn a_track_lost_before_its_first_report_does_not_open_where_another_stood() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let _track = ReplayableTrack::set("https://example.invalid/track-2.flac");
    let mut h = harness();
    h.player.set_played_position(100.0);
    let (events, _commands) = engage_exclusive(&mut h);
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    let mut load = load_req(2, "track-2");
    load.resume_policy = ResumePolicy::SdkSeeks;
    let _ = h.player.handle_load(load, false);
    let stream_id = h.player.exclusive.stream_id.unwrap();
    let length = ExclusiveEvent::Duration {
        stream_id,
        secs: 200.0,
    };
    let lost = ExclusiveEvent::EndpointFailed(EndpointFailure::Lost("unplugged".into()));
    for event in [length, lost] {
        events.send(event).unwrap();
    }
    h.player.poll_exclusive_events();

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );
    h.player.handle_play();

    assert_eq!(h.player.exclusive.last_pos, Some(0.0));
}

/// A Play with the device still away. TIDAL stops the track on `NotFound`, which is for a load; on
/// a loss it keeps the track, and the next Play finds it in its place.
#[test]
fn a_device_gone_at_open_keeps_only_a_track_whose_length_was_told() {
    let at_init = || ExclusiveEvent::EndpointFailed(EndpointFailure::GoneAtOpen("gone".into()));
    // ALSA looks the card up again at each open.
    let at_lookup = || ExclusiveEvent::DeviceNotFound("gone".into());
    for (announced, gone, told) in [
        (true, at_init(), DeviceErrorKind::Disconnected),
        (true, at_lookup(), DeviceErrorKind::Disconnected),
        (false, at_init(), DeviceErrorKind::NotFound),
        (false, at_lookup(), DeviceErrorKind::NotFound),
    ] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, announced);
        let (events, _commands) = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.exclusive.last_pos = Some(26.0);
        events.send(gone).unwrap();

        h.player.poll_exclusive_events();

        let heard = h.events.lock().unwrap();
        let errors: Vec<_> = heard
            .iter()
            .filter_map(|ev| match ev {
                PlayerEvent::DeviceError(kind) => Some(*kind),
                _ => None,
            })
            .collect();
        assert_eq!(errors, [told], "announced {announced}");
        assert!(!h.player.is_playing);
        let kept = matches!(
            h.player.held(),
            crate::player::thread::device::Held::Track(_)
        );
        assert_eq!(kept, announced);
        assert_eq!(h.player.last_bypass_position(), Some(26.0));
    }
}

/// TIDAL's button shows a Play from the click, and its player drops a `paused` that follows no
/// `active`: the next click would pause. A newer load on its way would take that `active` for its own.
#[test]
fn a_play_no_output_takes_is_told_active_unless_live_or_replaced() {
    for (exclusive, live, replaced) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (false, false, false),
    ] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        if exclusive {
            let (events, _commands) = engage_exclusive(&mut h);
            h.player.exclusive.stream_id = Some(7);
            h.player.backend_live = live;
            h.player.loading_gen = replaced.then_some(9);
            let gone = EndpointFailure::GoneAtOpen("gone".into());
            events.send(ExclusiveEvent::EndpointFailed(gone)).unwrap();
            h.player.poll_exclusive_events();
        } else {
            h.player.has_track = false;
            h.player.is_playing = false;
            h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
            h.player.handle_play();
        }

        let stamps = state_stamps(&h.events);
        let states: Vec<_> = stamps.into_iter().map(|(state, _)| state).collect();
        let told: &[_] = if live || replaced {
            &[PlaybackState::Paused]
        } else {
            &[PlaybackState::Active, PlaybackState::Paused]
        };
        assert_eq!(
            states, told,
            "exclusive {exclusive}, live {live}, replaced {replaced}"
        );
    }
}
