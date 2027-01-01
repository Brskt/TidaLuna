//! Tests for `src/player/thread/device/mod.rs`, attached to it by `#[path]`. The switches between
//! outputs are driven in `bypass.rs`'s tests.

#[cfg(target_os = "linux")]
use crate::player::thread::harness::harness;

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
