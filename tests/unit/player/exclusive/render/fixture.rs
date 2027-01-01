//! The stream and the device that the tests of `src/player/exclusive/render/` share, attached once
//! to its `mod.rs` by `#[path]`.

use crate::player::exclusive::device::{ExclusiveDevice, ExclusiveStream};
use crate::player::exclusive::pcm::PcmLayout;
use crate::player::exclusive::{EndpointFailure, ExclusiveEvent, StreamStart};
use std::sync::atomic::{AtomicBool, AtomicU64};
use std::sync::{Arc, Mutex};

/// The seq of the load that opened the stream a context holds.
pub(super) const OPENED_UNDER: u32 = 3;

/// Stream 7, opened under `OPENED_UNDER`.
pub(super) fn stream_seven(start_paused: bool) -> StreamStart {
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

const FAKE_BUFFER: usize = 1_000;
const FAKE_PERIOD: usize = 300;
const FRAME_BYTES: usize = 4;

/// What the fake device played.
pub(super) static HEARD: Mutex<Vec<u8>> = Mutex::new(Vec::new());

pub(super) struct FakeDevice;

pub(super) struct FakeStream {
    pub(super) queued: Vec<u8>,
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
