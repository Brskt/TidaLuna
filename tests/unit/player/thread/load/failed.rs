//! Tests for `src/player/thread/load/failed.rs`, attached to it by `#[path]`.

use crate::player::thread::harness::{harness, local_stop};
use crate::player::thread::load::tests::last_media_error;
use crate::player::{PlaybackState, PlayerCommand, PlayerEvent};
use std::sync::atomic::Ordering::Relaxed;

/// A fetch that failed never reached `handle_load`: the thread's own id still names the previous
/// track, and the id has to come from the command. A load a newer one superseded reports nothing.
#[tokio::test]
async fn a_fetch_failure_names_the_track_its_load_carried_unless_superseded() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    for (generations_behind, expected) in
        [(0u32, Some((9, Some("120002099".to_string())))), (1, None)]
    {
        let mut h = harness();
        h.player.current_product_id = Some("previous".to_string());

        h.player.handle_command(PlayerCommand::LoadFailed {
            error: "HTTP 403 Forbidden".to_string(),
            code: crate::player::MediaErrorCode::NoSuchFile,
            seq: 9,
            load_gen: crate::player::current_gen().wrapping_sub(generations_behind),
            product_id: Some("120002099".to_string()),
        });

        assert_eq!(
            last_media_error(&h.events),
            expected,
            "a load {generations_behind} generations behind"
        );
    }
}

/// No answer leaves a page's load pending, with no length to settle it. A cast's is told, as any
/// failed fetch.
#[tokio::test]
async fn an_unanswered_load_stays_pending_unless_it_is_a_casts() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    for (origin, code, settled) in [
        (crate::player::LoadOrigin::Local, "no_connection", false),
        (crate::player::LoadOrigin::Connect, "no_such_file", true),
    ] {
        let mut h = harness();

        h.player.handle_command(PlayerCommand::LoadFailed {
            error: "request failed".to_string(),
            code: crate::player::MediaErrorCode::NoConnection,
            seq: 9,
            load_gen: crate::player::begin_load(origin),
            product_id: None,
        });

        let events = h.events.lock().unwrap();
        assert!(events.iter().any(|e| matches!(
            e,
            PlayerEvent::MediaError { code: told, .. } if told.as_str() == code
        )));
        let length = events
            .iter()
            .any(|e| matches!(e, PlayerEvent::Duration(..)));
        assert_eq!(length, settled, "{code}");
    }
}

/// A failed load clears the flag every position emitter keys on; the fields describing that
/// position have to fall with it. The seek answer is the shortest path to the consequence: it
/// would otherwise carry the replaced track's position under the failed load's seq.
#[test]
fn a_failed_load_leaves_no_position_from_the_track_it_replaced() {
    let mut h = harness();
    h.player.sample_rate = 1;
    h.player.channels = 1;
    // Where the previous track stood when this load tore its pipeline down.
    h.player.played_samples.store(30, Relaxed);
    h.player.current_duration = 240.0;
    h.player.decode_cmd_tx = None;

    h.player.abandon_failed_load();
    h.player.handle_seek(120.0);

    assert_eq!(
        h.player.current_duration, 0.0,
        "a length belongs to a track, and the one it was measured on is gone"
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
        vec![0.0],
        "the answer cannot be where a track this load already replaced stood"
    );
}

/// The SDK's load(B) whose fetch dies before `handle_load`: its `reset()` stops A, the failure is
/// reported, and A is gone at B's seq; no Play resumes it under B's product. A failure a newer
/// load superseded owns nothing: the state is that load's to settle.
#[tokio::test]
async fn a_failed_load_retires_the_held_track_unless_a_newer_one_superseded_it() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    for superseded in [false, true] {
        let mut h = harness();
        let generation = crate::player::current_gen();
        h.player
            .handle_command(PlayerCommand::Stop(1, local_stop()));
        h.player
            .handle_command(PlayerCommand::LoadStarted { generation });
        h.player.handle_command(PlayerCommand::LoadFailed {
            error: "HTTP 403 Forbidden".to_string(),
            code: crate::player::MediaErrorCode::NoSuchFile,
            seq: 9,
            load_gen: generation.wrapping_sub(u32::from(superseded)),
            product_id: Some("120002099".to_string()),
        });
        h.player
            .handle_command(PlayerCommand::LoadSettled { generation });

        if superseded {
            assert!(h.player.has_track, "a stale failure retired the held track");
            continue;
        }
        let events = h.events.lock().unwrap();
        assert!(
            matches!(
                events.last(),
                Some(PlayerEvent::StateChange(PlaybackState::Stopped, 9))
            ),
            "the paused track outlived the load that replaced it: {:?}",
            events.last()
        );
        drop(events);
        h.player.handle_play();
        assert!(!h.player.is_playing, "the replaced track was resumed");
    }
}
