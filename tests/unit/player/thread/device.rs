//! Tests for `src/player/thread/device/mod.rs`, attached to it by `#[path]`. The switches themselves
//! are driven through the `harness` fixture in `bypass.rs`'s tests; this file holds the rule
//! they share.

use super::{Held, HeldFacts, SwitchRearm};
use crate::player::buffer::RamBuffer;
#[cfg(target_os = "linux")]
use crate::player::thread::harness::harness;
use crate::state::{RetainedTrack, TrackInfo};

fn retained(load_gen: u32) -> RetainedTrack {
    RetainedTrack {
        track: TrackInfo {
            url: "https://example.invalid/track-1.flac".to_string(),
            key: String::new(),
            format: "flac".to_string(),
            product_id: None,
            gains: crate::player::normalization::TrackGains::UNITY,
        },
        load_gen,
    }
}

/// The DASH case. Asking the retained source first is what refused every exclusive or ASIO
/// switch on such a track.
#[test]
fn a_whole_track_is_reused_with_nothing_retained() {
    let whole = RamBuffer::from_complete(vec![1, 2, 3]);

    assert!(matches!(
        SwitchRearm::choose(Some(&whole), None),
        SwitchRearm::Reuse(buffer) if buffer.is_same_stream(&whole)
    ));
}

#[test]
fn a_whole_track_is_reused_even_with_a_source_retained() {
    let whole = RamBuffer::from_complete(vec![1, 2, 3]);

    assert!(matches!(
        SwitchRearm::choose(Some(&whole), Some(retained(7))),
        SwitchRearm::Reuse(buffer) if buffer.is_same_stream(&whole)
    ));
}

#[test]
fn a_streaming_track_replays_its_retained_source() {
    let (streaming, _writer) = RamBuffer::new_for_test(1_000);

    assert!(matches!(
        SwitchRearm::choose(Some(&streaming), Some(retained(7))),
        SwitchRearm::Replay(RetainedTrack { load_gen: 7, .. })
    ));
}

#[test]
fn a_cancelled_track_is_never_reused() {
    let whole = RamBuffer::from_complete(vec![1, 2, 3]);
    whole.cancel();

    assert!(matches!(
        SwitchRearm::choose(Some(&whole), None),
        SwitchRearm::AwaitLoad
    ));
    assert!(matches!(
        SwitchRearm::choose(Some(&whole), Some(retained(7))),
        SwitchRearm::Replay(_)
    ));
}

/// A buffer outliving its track brings nothing back on a switch: an ended track restarted there
/// played what the listener had finished, and a released one superseded by a newer load played
/// the track they left. A live one always follows, whatever loads meanwhile.
#[test]
fn a_switch_brings_back_only_the_track_the_session_still_holds() {
    let whole = RamBuffer::from_complete(vec![1, 2, 3]);
    let facts = |has_track, has_identity, load_in_flight, published_by_buffer| HeldFacts {
        buffer: Some(&whole),
        has_track,
        has_identity,
        load_in_flight,
        published_by_buffer,
    };
    let track = |held: Held<'_>| matches!(held, Held::Track(b) if b.is_same_stream(&whole));
    // Live: held, even under a newer load that has not landed.
    assert!(track(Held::of(facts(true, true, true, false))));
    // Released, and still the session's source.
    assert!(track(Held::of(facts(false, true, false, true))));
    // Released, then a newer load published (and failed, or never landed).
    assert!(matches!(
        Held::of(facts(false, true, false, false)),
        Held::Gone
    ));
    // Released, a newer load in flight.
    assert!(matches!(
        Held::of(facts(false, true, true, true)),
        Held::Gone
    ));
    // Ended: no identity left.
    assert!(matches!(
        Held::of(facts(false, false, false, true)),
        Held::Gone
    ));
    let cold = HeldFacts {
        buffer: None,
        has_track: false,
        has_identity: false,
        load_in_flight: false,
        published_by_buffer: false,
    };
    assert!(matches!(Held::of(cold), Held::Unheld));
    // Gone brings nothing back, even with a source retained.
    assert!(matches!(
        SwitchRearm::for_held(Held::Gone, Some(retained(7))),
        SwitchRearm::AwaitLoad
    ));
}

#[test]
fn no_buffer_at_all_falls_to_what_is_retained() {
    assert!(matches!(
        SwitchRearm::choose(None, Some(retained(7))),
        SwitchRearm::Replay(_)
    ));
    assert!(matches!(
        SwitchRearm::choose(None, None),
        SwitchRearm::AwaitLoad
    ));
}

/// A stream on the default follows it to a headset plugged in later: its device picked by name is
/// where it started, not where it plays. The picks TIDAL sends again at each play change nothing.
#[cfg(target_os = "linux")]
#[test]
fn a_pick_reopens_the_output_unless_the_stream_already_answers_it() {
    use crate::player::thread::{OpenStream, output::OutputStream};
    for (follows_default, pick, kept) in [
        (true, "speakers", false),
        (true, "auto", true),
        (false, "speakers", true),
    ] {
        let (playback, _desk, _lost) = crate::player::pulse::tests::open(None, 0);
        let mut h = harness();
        h.player.outputs.server.hear(Some(Vec::new()));
        h.player.current_output_name = Some("speakers".to_string());
        h.player.output_is_default = follows_default;
        h.player.cpal_stream = Some(OpenStream {
            stream: OutputStream::Server(playback),
        });

        h.player
            .handle_set_audio_device(pick.to_string(), crate::player::OutputMode::Shared);

        assert_eq!(
            h.player.cpal_stream.is_some(),
            kept,
            "{pick}, following the default: {follows_default}"
        );
    }
}
