//! Tests for `src/player/exclusive/render/mod.rs`, attached to it by `#[path]`.

use super::*;
use crate::player::PlaybackState;
use std::sync::Mutex;
use std::sync::atomic::AtomicBool;

type Ctx = RenderContext<FakeStream>;

#[test]
fn push_reclaims_played_prefix() {
    let mut ctx = Ctx::new();
    ctx.current_stream_id = Some(7);

    ctx.handle_push_pcm(7, vec![1u8; 1000]);
    assert_eq!(ctx.pcm_data.len(), 1000);

    // Simulate the render loop consuming 600 bytes.
    ctx.write_cursor = 600;
    ctx.handle_push_pcm(7, vec![2u8; 500]);
    // Played prefix reclaimed: only the 400 unplayed + 500 new bytes remain.
    assert_eq!(ctx.write_cursor, 0);
    assert_eq!(ctx.pcm_data.len(), 900);
    assert_eq!(ctx.pcm_data[0], 1);
    assert_eq!(ctx.pcm_data[400], 2);

    // A stale stream's push is dropped.
    ctx.handle_push_pcm(8, vec![3u8; 100]);
    assert_eq!(ctx.pcm_data.len(), 900);
}

#[test]
fn reset_for_seek_credits_discarded_audio_as_consumed() {
    let mut ctx = Ctx::new();
    ctx.current_stream_id = Some(7);
    ctx.pcm_sample_rate = 44100;

    ctx.handle_push_pcm(7, vec![1u8; 1000]);
    ctx.write_cursor = 600;
    // The reset answers the seek on `event_tx`; the receiver stays alive, letting the
    // send behave as it does in production, where the player thread is listening.
    let (event_tx, _event_rx) = mpsc::channel();
    ctx.handle_reset_for_seek(&event_tx, 7, 1, 0.0);

    // The 400 unplayed bytes were discarded: credited to the throttle.
    assert_eq!(ctx.consumed.load(Relaxed), 400);
    assert_eq!(ctx.pcm_data.len(), 0);
    assert_eq!(ctx.write_cursor, 0);
}

/// Stream 7 under a running clock, with frames queued.
fn ctx_running() -> Ctx {
    let mut ctx = Ctx::new();
    ctx.client_started = true;
    ctx.endpoint_dirty = true;
    ctx.current_stream_id = Some(7);
    ctx.pcm_sample_rate = 44100;
    ctx.frames_played = 999;
    ctx
}

#[test]
fn seek_rebases_the_position_and_rearms_the_cushion_under_a_running_clock() {
    let mut ctx = ctx_running();
    ctx.stream = Some(FakeStream { queued: Vec::new() });
    let (event_tx, event_rx) = mpsc::channel();

    ctx.handle_reset_for_seek(&event_tx, 7, 3, 2.0);

    // Stopping the clock to flush costs seconds per seek on some drivers.
    assert!(ctx.endpoint_dirty);
    assert_eq!(ctx.frames_played, 88200);
    assert!(ctx.pending_start);
    assert!(!ctx.stream_ended);
    assert!(matches!(
        event_rx.try_recv(),
        Ok(ExclusiveEvent::SeekSettled {
            stream_id: 7,
            gen_id: 3,
            refused: false,
            ..
        })
    ));
}

#[test]
fn a_seek_for_a_superseded_stream_changes_nothing() {
    let mut ctx = ctx_running();
    let (event_tx, event_rx) = mpsc::channel();

    ctx.handle_reset_for_seek(&event_tx, 8, 1, 2.0);

    assert_eq!(ctx.frames_played, 999);
    assert!(!ctx.pending_start);
    assert!(event_rx.try_recv().is_err());
}

/// The seq of the load that opened the stream a context holds.
const OPENED_UNDER: u32 = 3;

fn ctx_on(state: RenderState, stream_id: u32) -> Ctx {
    let mut ctx = Ctx::new();
    ctx.current_stream_id = Some(stream_id);
    ctx.opened_under = OPENED_UNDER;
    ctx.state = state;
    ctx
}

#[test]
fn a_play_for_the_live_stream_resumes_a_parked_render() {
    // A `Pause` and the `Play` answering it can reach the playing loop in one sweep. Read as a
    // no-op there, that Play would leave the render parked until a second one.
    let mut ctx = ctx_on(RenderState::Paused, 7);
    let (event_tx, event_rx) = mpsc::channel();

    ctx.apply_play(&event_tx, 7);

    assert!(matches!(ctx.state, RenderState::Playing));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(ExclusiveEvent::StateChange {
            opened_under: OPENED_UNDER,
            state: PlaybackState::Active
        })
    ));
}

/// Stream 7, opened under `OPENED_UNDER`.
fn stream_seven(start_paused: bool) -> StreamStart {
    StreamStart {
        stream_id: 7,
        opened_under: OPENED_UNDER,
        sample_rate: 44_100,
        channels: 2,
        bits_per_sample: 16,
        duration_secs: 180.0,
        start_secs: 0.0,
        start_paused,
        consumed: Arc::new(AtomicU64::new(0)),
        cancel: Arc::new(AtomicBool::new(false)),
        gains: crate::player::normalization::TrackGains::UNITY,
    }
}

#[test]
fn an_adopted_stream_announces_its_length_then_its_start_state_under_its_load() {
    for (start_paused, held, reported) in [
        (false, RenderState::Playing, PlaybackState::Active),
        (true, RenderState::Paused, PlaybackState::Paused),
    ] {
        let mut ctx = Ctx::new();
        let (event_tx, event_rx) = mpsc::channel();
        ctx.adopt_stream(&event_tx, stream_seven(start_paused));

        assert!(ctx.state == held, "start_paused {start_paused}");
        assert_eq!(ctx.opened_under, OPENED_UNDER);
        assert!(matches!(
            event_rx.try_recv(),
            Ok(ExclusiveEvent::Duration { stream_id: 7, .. })
        ));
        assert!(
            matches!(
                event_rx.try_recv(),
                Ok(ExclusiveEvent::StateChange {
                    opened_under: OPENED_UNDER,
                    state
                }) if state == reported
            ),
            "start_paused {start_paused}"
        );
    }
}

#[test]
fn a_pause_latched_before_the_adoption_starts_the_stream_paused_under_its_load() {
    let mut ctx = Ctx::new();
    let (event_tx, event_rx) = mpsc::channel();
    ctx.pending_transport = Some((7, false));

    ctx.adopt_stream(&event_tx, stream_seven(false));

    assert!(ctx.pending_transport.is_none());
    let _length = event_rx.try_recv();
    assert!(matches!(
        event_rx.try_recv(),
        Ok(ExclusiveEvent::StateChange {
            opened_under: OPENED_UNDER,
            state: PlaybackState::Paused
        })
    ));
}

#[test]
fn a_pause_for_the_live_stream_reports_the_load_that_opened_it() {
    // The report can reach the player after a track change, and the seq is all that tells it
    // whose pause this is.
    let mut ctx = ctx_on(RenderState::Playing, 7);
    let (event_tx, event_rx) = mpsc::channel();

    ctx.apply_pause(&event_tx, 7);

    assert!(matches!(ctx.state, RenderState::Paused));
    assert!(matches!(
        event_rx.try_recv(),
        Ok(ExclusiveEvent::StateChange {
            opened_under: OPENED_UNDER,
            state: PlaybackState::Paused
        })
    ));
}

#[test]
fn a_pause_for_a_stream_not_yet_adopted_is_latched_and_reports_nothing() {
    let mut ctx = ctx_on(RenderState::Playing, 7);
    let (event_tx, event_rx) = mpsc::channel();

    ctx.apply_pause(&event_tx, 8);

    assert_eq!(ctx.pending_transport, Some((8, false)));
    assert!(matches!(ctx.state, RenderState::Playing));
    assert!(
        event_rx.try_recv().is_err(),
        "a latched Pause announced a pause the render never made"
    );
}

#[test]
fn a_play_for_a_stream_not_yet_adopted_is_latched_never_applied() {
    // Its `StartStream` lands only after the decoder's probe. Resuming here would start the
    // context still armed for the previous track.
    let mut ctx = ctx_on(RenderState::Paused, 7);
    let (event_tx, event_rx) = mpsc::channel();

    ctx.apply_play(&event_tx, 8);

    assert_eq!(ctx.pending_transport, Some((8, true)));
    assert!(matches!(ctx.state, RenderState::Paused));
    assert!(
        event_rx.try_recv().is_err(),
        "a latched Play announced a resume the render never made"
    );
}

const FAKE_BUFFER: usize = 1_000;
const FAKE_PERIOD: usize = 300;
const FRAME_BYTES: usize = 4;

/// What the fake device played.
static HEARD: Mutex<Vec<u8>> = Mutex::new(Vec::new());

struct FakeDevice;

struct FakeStream {
    queued: Vec<u8>,
}

impl ExclusiveDevice for FakeDevice {
    type Stream = FakeStream;

    fn connect(_device_id: &str) -> Result<Self, ExclusiveEvent> {
        Ok(Self)
    }

    fn open(&mut self, _start: &StreamStart) -> Result<FakeStream, ExclusiveEvent> {
        Ok(FakeStream { queued: Vec::new() })
    }
}

impl ExclusiveStream for FakeStream {
    fn layout(&self) -> PcmLayout {
        PcmLayout::Int16
    }

    fn buffer_frames(&self) -> u32 {
        FAKE_BUFFER as u32
    }

    fn wait(&mut self, _timeout_ms: u32) {
        let period = (FAKE_PERIOD * FRAME_BYTES).min(self.queued.len());
        HEARD.lock().unwrap().extend(self.queued.drain(..period));
    }

    fn free_frames(&mut self) -> Result<usize, EndpointFailure> {
        Ok(FAKE_BUFFER - self.queued.len() / FRAME_BYTES)
    }

    /// Only a paused stream is asked, and this device is gone by then.
    fn check(&mut self) -> Result<(), EndpointFailure> {
        Err(EndpointFailure::Lost("unplugged".into()))
    }

    fn write(&mut self, data: &[u8]) -> Result<(), EndpointFailure> {
        self.queued.extend_from_slice(data);
        Ok(())
    }

    fn start(&mut self) {}

    fn stop(&mut self) {}

    fn flush(&mut self) {}

    fn play_out(&mut self) {
        while !self.queued.is_empty() {
            self.wait(0);
        }
    }
}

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
