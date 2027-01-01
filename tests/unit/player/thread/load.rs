//! Tests for `src/player/thread/load/mod.rs`, attached to it by `#[path]`. The player under test
//! comes from the `harness` fixture the sidecars of `thread/` share.

use crate::player::thread::harness::{Spy, harness, load_req, load_req_of, local_stop};
use crate::player::{LoadRequest, PlaybackState, PlayerCommand, PlayerEvent, ResumePolicy};

/// The track id stamped on the last announced length. The outer `Option` says whether a length
/// was announced at all, the inner one which track it was measured on.
pub(super) fn last_duration_track(events: &Spy) -> Option<Option<String>> {
    events.lock().unwrap().iter().rev().find_map(|ev| match ev {
        PlayerEvent::Duration(_, _, id) => Some(id.clone()),
        _ => None,
    })
}

/// The chain the measured-length fix rests on: the id a load carries becomes the thread's, and
/// the thread's is what stamps every length it announces. Unprobeable bytes reach that
/// announcement without a decoder or a device, which is what keeps this test in a suite where
/// nothing opens an audio endpoint.
#[tokio::test]
async fn an_announced_length_names_the_track_its_load_carried() {
    // Held for the reason given in the `load_state` tests: this samples the process-wide generation
    // and `handle_load` reads it again; a mint from another test landing between the two
    // makes the load read as stale and ignored.
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();

    let delivered = h.player.handle_load(
        LoadRequest {
            buffer: crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
            load_gen: crate::player::current_gen(),
            seq: 7,
            track_id: "track-1".to_string(),
            product_id: Some("120002099".to_string()),
            resume_policy: ResumePolicy::Restart,
            load_start: std::time::Instant::now(),
            cached: Some(crate::player::cache::Generation::NONE),
            format: "flac".to_string(),
            gains: crate::player::normalization::TrackGains::UNITY,
        },
        false,
    );

    assert!(!delivered, "three bytes cannot probe as audio");
    assert_eq!(
        h.player.current_product_id.as_deref(),
        Some("120002099"),
        "the load's own id never reached the thread"
    );
    assert_eq!(
        last_duration_track(&h.events),
        Some(Some("120002099".to_string())),
        "the announced length named a track other than the load it came from"
    );
}

/// The id and seq stamped on the last media error, the outer `Option` saying whether one was raised.
pub(super) fn last_media_error(events: &Spy) -> Option<(u32, Option<String>)> {
    events.lock().unwrap().iter().rev().find_map(|ev| match ev {
        PlayerEvent::MediaError {
            seq, product_id, ..
        } => Some((*seq, product_id.clone())),
        _ => None,
    })
}

/// The renderer refuses a track it loaded itself on the name its failure carries. A probe
/// failure must name the load that failed, not the track the thread held before it. Then the
/// SDK's load is settled with a length of 0 and the track ends: left at Playing, the OS controls
/// and a phone go on showing a track that is gone.
#[tokio::test]
async fn a_probe_failure_names_its_load_and_ends_the_track() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    // What the track this load replaces left standing.
    h.player.is_playing = true;

    let delivered = h.player.handle_load(
        LoadRequest {
            buffer: crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
            load_gen: crate::player::current_gen(),
            seq: 7,
            track_id: "track-1".to_string(),
            product_id: Some("120002099".to_string()),
            resume_policy: ResumePolicy::Restart,
            load_start: std::time::Instant::now(),
            cached: Some(crate::player::cache::Generation::NONE),
            format: "flac".to_string(),
            gains: crate::player::normalization::TrackGains::UNITY,
        },
        false,
    );

    assert!(!delivered, "three bytes cannot probe as audio");
    assert_eq!(
        last_media_error(&h.events),
        Some((7, Some("120002099".to_string())))
    );
    let events = h.events.lock().unwrap();
    let from_error = events
        .iter()
        .position(|ev| matches!(ev, PlayerEvent::MediaError { .. }))
        .expect("the failure is reported");
    assert!(
        matches!(
            &events[from_error + 1..],
            [
                PlayerEvent::Duration(d, 7, Some(p)),
                PlayerEvent::StateChange(PlaybackState::Stopped, 7),
            ] if *d == 0.0 && p == "120002099"
        ),
        "the error, then the length the SDK awaits, then the end: {:?}",
        &events[from_error..]
    );
    assert!(!h.player.has_track && !h.player.is_playing);
    assert!(h.player.current_track_id.is_none());
    assert_eq!(h.player.idle_state, PlaybackState::Stopped);
}

/// After a load names a track again, a Play is a Play of that track; a load a newer one
/// superseded names nothing, and leaves the track as orphaned as it was.
#[tokio::test]
async fn a_load_lifts_the_orphaning_unless_a_newer_one_superseded_it() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    for (generations_behind, orphaned) in [(0u32, false), (1, true)] {
        let mut h = harness();
        h.player
            .handle_command(PlayerCommand::Stop(1, local_stop()));
        h.player.handle_command(PlayerCommand::Orphan);

        h.player.handle_load(
            LoadRequest {
                load_gen: crate::player::current_gen().wrapping_sub(generations_behind),
                ..load_req(2, "track-2")
            },
            false,
        );

        assert_eq!(
            h.player.orphaned, orphaned,
            "a load {generations_behind} generations behind"
        );
    }
}

/// Both candidates compete for one slot: taking only the winner leaves the loser armed for the
/// next read. A load announces where it will open before the backend is chosen: the
/// announced position has to be the one the stream opens at.
#[cfg(target_os = "windows")]
#[test]
fn the_start_position_is_the_queued_seek_else_the_auto_resume_and_taking_retires_both() {
    for (queued, auto_resume, expected) in [
        (Some(10.0), Some(45.0), Some(10.0)),
        (None, Some(45.0), Some(45.0)),
    ] {
        let mut h = harness();
        h.player.user_seek_override = queued.map(|time| ("track-1".to_string(), time));
        h.player.pending_resume_seek = auto_resume;

        assert_eq!(
            h.player.start_position(),
            expected,
            "announced, queued {queued:?} auto-resume {auto_resume:?}"
        );
        assert_eq!(
            h.player.take_start_position(),
            expected,
            "opened at, queued {queued:?} auto-resume {auto_resume:?}"
        );
        assert_eq!(
            h.player.pending_resume_seek, None,
            "left armed, the next play seeks back to the auto-resume: queued {queued:?}"
        );
        assert!(h.player.user_seek_override.is_none(), "queued {queued:?}");
    }
}

/// A skip ends the download whose header is still being read, and the read fails. The page already
/// waits on the newer track, and would take the error for that one's.
#[tokio::test]
async fn a_track_replaced_while_its_header_is_read_reports_no_error() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (buffer, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000_000);
    let request = load_req_of(buffer.clone(), 7, "track-1");
    let skip = std::thread::spawn(move || {
        let deadline = std::time::Instant::now() + crate::state::HANG_GUARD;
        while !buffer.is_stalled() && std::time::Instant::now() < deadline {
            std::thread::yield_now();
        }
        crate::player::begin_load(crate::player::LoadOrigin::Local);
        buffer.cancel();
    });

    assert!(!h.player.handle_load(request, false));

    skip.join().unwrap();
    let events = h.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::MediaError { .. })),
        "{events:?}"
    );
}
