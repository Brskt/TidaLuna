//! Tests for `src/player/thread/playback.rs`, attached to it by `#[path]`.

use super::decode_failure_needs_settle;
use super::{relays_backend_state, stream_state_seq};
use crate::player::PlaybackState::{Active, Paused, Stopped};
use crate::player::thread::DecodeEvent;
use crate::player::thread::harness::{harness, held_count};
use std::sync::atomic::Ordering::Relaxed;

/// Every command wakes the loop: two polls can come closer together than the device pulls.
#[test]
fn polls_with_no_device_buffer_between_them_do_not_end_the_track() {
    let mut h = harness();
    h.player.played_samples.store(1_000, Relaxed);
    // A hold from before this end of file, left by a seek answered late, must not count.
    held_count(&mut h.player, 1_000);
    h.decode_events.send(DecodeEvent::Finished).unwrap();

    h.player.poll_playback();
    h.player.poll_playback();

    assert!(h.player.has_track, "the end of the track was cut off");
}

#[test]
fn a_pause_does_not_count_toward_the_drain() {
    let mut h = harness();
    h.player.pending_complete = true;
    h.player.played_samples.store(1_000, Relaxed);
    held_count(&mut h.player, 1_000);

    h.player.handle_pause();
    h.player.poll_playback();
    // Resumed without `handle_play`, which opens a real output.
    h.player.is_playing = true;
    h.player.poll_playback();

    assert!(
        h.player.has_track,
        "the resume completed a track whose count the pause had frozen"
    );
}

/// Dropping the stream drops what its server still holds of the track.
#[cfg(target_os = "linux")]
#[test]
fn a_track_ends_only_once_its_server_has_played_it() {
    use crate::player::pulse::tests::open;
    use crate::player::thread::{OpenStream, output::OutputStream};
    for (latency_usec, ended) in [(75_000, true), (2_000_000, false)] {
        let (playback, _desk, _lost) = open(None, latency_usec);
        let mut h = harness();
        h.player.cpal_stream = Some(OpenStream {
            stream: OutputStream::Server(playback),
        });
        h.player.pending_complete = true;
        h.player.played_samples.store(1_000, Relaxed);
        // The count has stood for a second.
        held_count(&mut h.player, 1_000);

        h.player.poll_playback();

        assert_eq!(!h.player.has_track, ended, "latency {latency_usec} us");
    }
}

/// The decoder took the first seek and refused the second: the position follows the first.
#[test]
fn a_superseded_seek_the_decoder_took_still_rebases_the_position() {
    let mut h = harness();
    h.player.seek_ack_gen = 2;
    h.player.seeking = true;
    h.player.decoded_samples.store(882_000, Relaxed);
    for (gen_id, refused) in [(1, false), (2, true)] {
        h.decode_events
            .send(DecodeEvent::SeekComplete {
                gen_id,
                position: 10.0,
                refused,
            })
            .unwrap();
    }
    h.player.poll_playback();
    assert_eq!(h.player.played_samples.load(Relaxed), 882_000);
}

/// A stop's late pause ack, or an `active` that raced it, lands after `stopped` and leaves the page
/// on it. A play since the stop makes both the page's again, a pause since it its pause; a retired
/// stream's states keep relaying, its pause being the page's only NOT_PLAYING for it.
#[test]
fn a_stopped_streams_late_pause_or_start_stays_off_the_page() {
    for (state, opened_under, idle, playing, expected) in [
        (Paused, 5, Stopped, false, false),
        (Paused, 5, Stopped, true, true),
        (Active, 5, Stopped, false, false),
        (Active, 5, Stopped, true, true),
        (Paused, 5, Paused, false, true),
        (Paused, 4, Stopped, false, true),
    ] {
        assert_eq!(
            relays_backend_state(state, opened_under, 5, idle, playing),
            expected,
            "relays_backend_state({state:?}, opened under {opened_under}, idle {idle:?}, playing {playing})"
        );
    }
}

/// A stop since the load moved the seq on and kept the stream: what it reports now belongs to
/// the stop's seq. A stream an earlier load opened keeps that load's seq, or its late pause
/// reads on the Connect receiver as the new track's own.
#[test]
fn a_bypass_state_travels_under_the_seq_of_the_load_that_opened_its_stream() {
    for (opened_under, load_seq, current_seq, expected) in
        [(5, 5, 5, 5), (5, 5, 7, 7), (4, 5, 5, 4), (4, 5, 8, 4)]
    {
        assert_eq!(
            stream_state_seq(opened_under, load_seq, current_seq),
            expected,
            "stream_state_seq({opened_under}, {load_seq}, {current_seq})"
        );
    }
}

/// Without a trailing Finished (`pending_complete` false) nothing else emits a terminal state;
/// with one, the drain gate (`played > 0`) can never pass before the first sample.
#[test]
fn a_decode_failure_settles_in_place_when_the_drain_path_cannot_take_over() {
    for (pending_complete, played_samples) in [(false, 0), (false, 4096), (true, 0)] {
        assert!(
            decode_failure_needs_settle(pending_complete, played_samples),
            "pending_complete {pending_complete}, played {played_samples}"
        );
    }
}
