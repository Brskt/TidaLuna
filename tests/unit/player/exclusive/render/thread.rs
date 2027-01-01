//! Tests for `src/player/exclusive/render/thread.rs`, attached to it by `#[path]`.

use super::render_thread;
use crate::player::exclusive::render::fixture::{FakeDevice, HEARD, stream_seven};
use crate::player::exclusive::{EndpointFailure, ExclusiveCommand, ExclusiveEvent};
use crate::player::normalization::Normalization;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, mpsc};
use std::time::Duration;

/// Nothing is written during a pause: unchecked, the loss would wait for the next Play, long
/// after TIDAL had moved to another output.
#[test]
fn a_device_lost_during_a_pause_is_told_without_a_play() {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let (event_tx, event_rx) = mpsc::channel();
    cmd_tx
        .send(ExclusiveCommand::StartStream(stream_seven(true)))
        .unwrap();
    let gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let render = std::thread::spawn(move || {
        render_thread::<FakeDevice>(
            "fake".into(),
            cmd_rx,
            event_tx,
            gain,
            Normalization::default(),
        )
    });

    let lost = |ev: &ExclusiveEvent| {
        matches!(ev, ExclusiveEvent::EndpointFailed(EndpointFailure::Lost(_)))
    };
    let wait = Duration::from_secs(10);
    let told = std::iter::from_fn(|| event_rx.recv_timeout(wait).ok()).any(|ev| lost(&ev));
    // Kept until here: a closed channel would end the render another way.
    drop(cmd_tx);
    render.join().unwrap();
    assert!(told);
}

#[test]
fn a_track_is_heard_whole_and_untouched() {
    // Past the first buffer, not a whole number of periods: the tail is a short write.
    let track: Vec<u8> = (1..=3_750u32).flat_map(u32::to_le_bytes).collect();
    let (cmd_tx, cmd_rx) = mpsc::channel();
    for command in [
        ExclusiveCommand::StartStream(stream_seven(false)),
        ExclusiveCommand::PushPcm {
            stream_id: 7,
            pcm_data: track.clone(),
        },
        ExclusiveCommand::EndStream { stream_id: 7 },
    ] {
        cmd_tx.send(command).unwrap();
    }
    // Hung up: the loop returns once the track is over.
    drop(cmd_tx);

    let gain = Arc::new(AtomicU32::new(1.0f32.to_bits()));
    let normalization = Normalization::default();
    let events = mpsc::channel().0;
    render_thread::<FakeDevice>(String::new(), cmd_rx, events, gain, normalization);

    assert!(HEARD.lock().unwrap().starts_with(&track));
}
