//! Tests for `src/player/thread/bypass/asio.rs`, attached to it by `#[path]`.

use crate::player::asio::host::{AsioEvent, AsioHandle};
use crate::player::thread::bypass::BypassStart;
use crate::player::thread::bypass::fixture::{ReplayableTrack, asio_harness, replay_requested};
use crate::player::thread::harness::{harness, load_req_of};
use crate::player::thread::wav_fixture::wav_s16_mono;
use crate::state::current_track_fixture::CurrentTrackSlot;
use std::sync::atomic::Ordering::Relaxed;

/// The whole chain a queued seek has to survive, which nothing exercised in one piece: a
/// parked switch, the shared fallback, the reap, and the backend that spends it.
#[test]
fn a_queued_seek_survives_a_parked_switch_through_the_reap() {
    let mut h = harness();
    h.player.is_playing = false;
    // No buffer to reuse: the switch takes its still-streaming arm and spawns no decoder.
    h.player.current_buffer = None;
    h.player.is_asio_mode = true;
    h.player.asio_handle = None;
    h.player.pending_device_switch = Some(("dev-1".to_string(), crate::player::OutputMode::Asio));
    h.player.user_seek_override = Some(("track-1".to_string(), 45.0));
    // A live track the switch can re-arm: with no buffer to reuse, it replays this one.
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");

    let started = h.player.start_bypass(
        crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
        true,
    );
    assert_eq!(
        started,
        BypassStart::NotEngaged,
        "a parked switch owns the next handle"
    );
    assert!(!h.player.is_asio_mode, "so this load plays shared");

    // Standing in for the shared fallback, which needs a real device to reach.
    if let Some(queued) = h.player.take_user_seek_override() {
        h.player.pending_resume_seek = Some(queued);
    }

    h.player.asio_teardown = Some(std::thread::spawn(|| {}));
    while !h.player.asio_teardown.as_ref().unwrap().is_finished() {
        std::thread::yield_now();
    }
    h.player.poll_asio_teardown();
    assert!(
        h.player.pending_device_switch.is_none(),
        "switch dispatched"
    );
    assert!(h.player.is_asio_mode, "ASIO owns the session again");

    assert_eq!(
        h.player.take_start_position(),
        Some(45.0),
        "the seek the listener asked for outlived the fallback and the reap"
    );
}

/// A mode picked while the driver drains is judged against the track playing at the reap. One it
/// cannot play goes to shared: keeping the current output would keep none.
#[test]
fn a_mode_the_track_cannot_play_parked_behind_the_drain_ends_in_shared() {
    let mut h = harness();
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");
    h.player.current_buffer = None;
    h.player.is_asio_mode = true;
    h.player.asio.skip_track = Some("track-1".to_string());
    h.player.pending_device_switch = Some(("dev-1".to_string(), crate::player::OutputMode::Asio));

    h.player.poll_asio_teardown();

    assert!(!h.player.is_asio_mode);
    assert!(replay_requested(&h.events), "nothing plays the track");
}

/// A refusal from a stream already superseded must not reach the track that replaced it (the
/// format half reads the TRACK's channel count); named for the stream still live it keeps every
/// effect, a rate refusal also barring the track from re-engaging ASIO. The exclusive twin
/// re-arms shared on any refusal, and may: no ASIO refusal takes the control thread down.
#[test]
fn an_asio_refusal_acts_only_for_the_stream_still_live() {
    for (rate, refused_stream, acts, skipped) in [
        (true, 1, false, None),
        (false, 1, false, None),
        (false, 2, true, None),
        (true, 2, true, Some("track-1")),
    ] {
        let (mut h, asio_events, cancel) = asio_harness(2);
        let stream_id = Some(refused_stream);
        let refusal = if rate {
            AsioEvent::RateUnsupported { stream_id }
        } else {
            AsioEvent::FormatUnsupported { stream_id }
        };

        asio_events.send(refusal).unwrap();
        h.player.poll_asio_events();

        let row = format!("rate: {rate}, refused stream {refused_stream} of live 2");
        assert_eq!(!h.player.is_asio_mode, acts, "ASIO state after {row}");
        assert_eq!(cancel.load(Relaxed), acts, "decoder cancel after {row}");
        if rate {
            assert_eq!(
                h.player.asio.skip_track.as_deref(),
                skipped,
                "skip after {row}"
            );
        }
    }
}

/// The player names the load on the stream's own `StartStream`, which is where every state the
/// backend reports for it takes its seq from.
#[tokio::test]
async fn an_asio_stream_is_opened_under_the_seq_of_the_load_that_spawned_it() {
    use crate::player::asio::host::AsioCommand;
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (handle, _events, commands) = AsioHandle::for_test();
    h.player.is_asio_mode = true;
    h.player.asio_handle = Some(handle);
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
        Ok(AsioCommand::StartStream { opened_under, .. }) => assert_eq!(opened_under, 7),
        _ => panic!("the decoder's first word was not the StartStream of the load"),
    }
}

/// The watchdog reads a frozen position as a dead clock. Under a network wait it is the ring that
/// starved, and ASIO was lost for the track with nothing said.
#[test]
fn a_reader_waiting_on_the_network_holds_the_asio_watchdog() {
    let _slot = CurrentTrackSlot::clear();
    let (mut h, _driver_events, _cancel) = asio_harness(1);
    let (streaming, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
    let mut reader = streaming.clone();
    let read = std::thread::spawn(move || std::io::Read::read(&mut reader, &mut [0u8; 8]));
    while !streaming.is_stalled() {
        std::thread::yield_now();
    }
    h.player.current_buffer = Some(streaming.clone());
    h.player.asio_watchdog_at =
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(3));

    h.player.poll_asio_events();

    streaming.cancel();
    let _ = read.join();
    assert!(
        h.player.is_asio_mode,
        "a network wait was judged a clock the driver cannot run"
    );
}
