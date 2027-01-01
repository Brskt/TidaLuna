//! Tests for `src/player/thread/device/loss.rs`, attached to it by `#[path]`.

use super::ReopenFacts;
use crate::player::PlayerEvent;
use crate::player::buffer::RamBuffer;
use crate::player::thread::harness::harness;

/// The reopen checks a default, then opens it: one gone in between waits armed for the next
/// device event. The page asked for nothing and hears nothing.
#[test]
fn a_failed_automatic_reopen_stays_armed_and_silent() {
    let mut h = harness();
    h.player.is_playing = false;
    h.player.current_buffer = Some(RamBuffer::from_complete(vec![0; 16]));
    // Present when checked, gone by the open: an absent named device resolves to nothing.
    h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());
    h.player.output_is_default = true;
    h.player.default_output_present = || true;
    h.player.reopen_default_on_arrival = true;

    h.player.reopen_lost_default_output();

    assert!(
        h.player.reopen_default_on_arrival,
        "the failed try spent the next device event's retry"
    );
    let events = h.events.lock().unwrap();
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, PlayerEvent::DeviceError(_))),
        "the page heard an error it never asked about: {events:?}"
    );
}

/// Hearing the list before the loss, TIDAL moves the music to the speakers, playing. An output
/// made again under the same name is another one: the old stream stays silent for ever.
#[cfg(target_os = "linux")]
#[test]
fn a_named_output_gone_from_the_last_list_is_a_loss_told_before_it() {
    use crate::player::DeviceErrorKind;
    use crate::player::pulse::tests::{open, sink_of};
    use crate::player::thread::{OpenStream, output::OutputStream};
    let (playback, _desk, _lost) = open(Some("headphones"), 0);
    let mut h = harness();
    // No server answers a unit test: this list stays the last one.
    let made_again = sink_of(2, "headphones");
    h.player.outputs.server.hear(Some(vec![made_again]));
    h.player.cpal_stream = Some(OpenStream {
        stream: OutputStream::Server(playback),
    });

    h.player.handle_devices_changed();

    let events = h.events.lock().unwrap();
    let told = |found: fn(&PlayerEvent) -> bool| events.iter().position(found);
    let lost = told(|e| matches!(e, PlayerEvent::DeviceError(DeviceErrorKind::Disconnected)));
    let listed = told(|e| matches!(e, PlayerEvent::AudioDevices(_)));
    assert!(lost.is_some() && lost < listed, "{events:?}");
}

/// The official engine re-inits on a default that appears after the last one went away. Ours
/// reopens only that output: never beside an exclusive or ASIO backend, under a
/// load, for a dead page, or while a Play waits on the SDK's answer to its NPD05.
#[test]
fn a_lost_default_output_reopens_only_when_nothing_else_owns_the_moment() {
    let ready = ReopenFacts {
        armed: true,
        stream_open: false,
        output_is_default: true,
        has_track: true,
        is_playing: false,
        load_in_flight: false,
        orphaned: false,
        bypass_busy: false,
    };
    assert!(ready.allow(), "the default came back and nothing reopened");
    type Block = fn(&mut ReopenFacts);
    let blockers: [(Block, &str); 8] = [
        (|f| f.armed = false, "no loss armed it"),
        (|f| f.stream_open = true, "a stream is open"),
        (|f| f.output_is_default = false, "a named output"),
        (|f| f.has_track = false, "no track held"),
        (|f| f.is_playing = true, "a Play awaits the SDK"),
        (|f| f.load_in_flight = true, "a load opens its own"),
        (|f| f.orphaned = true, "the page is gone"),
        (|f| f.bypass_busy = true, "exclusive or ASIO holds it"),
    ];
    for (block, what) in blockers {
        let mut facts = ready;
        block(&mut facts);
        assert!(!facts.allow(), "reopened although {what}");
    }
}
