use alsa::pcm::{Access, Format, HwParams, PCM, State};
use alsa::{Direction, ValueOr};
use std::time::{Duration, Instant};

use crate::player::exclusive::device::ExclusiveStream;
use crate::player::exclusive::pcm::PcmLayout;
use crate::player::exclusive::{EndpointFailure, StreamStart};
use crate::player::pulse::HwPcm;

/// 20 ms periods in a 100 ms buffer: a late wake is covered, and a seek lags 100 ms at most.
const PERIODS_PER_SEC: u32 = 50;
const BUFFERS_PER_SEC: u32 = 10;
/// How long the kernel may take to declare a card gone once its calls fail.
const UNPLUG_WAIT: Duration = Duration::from_millis(200);

/// What the card takes, the widest first: a shallower source fits a wider sample untouched. 16
/// bits cut a deeper one, and come last.
const SHAPES: [(Format, PcmLayout, bool); 4] = [
    (Format::S32LE, PcmLayout::Int32, false),
    (Format::S243LE, PcmLayout::Int24, false),
    (Format::S24LE, PcmLayout::Int32, true),
    (Format::S16LE, PcmLayout::Int16, false),
];

pub(super) enum OpenError {
    /// The card can play no track here: mono only, or none of the formats at any rate.
    Never,
    /// The card has no such rate or too few channels, or takes none of the formats at them.
    Format,
    /// It lists the format and fails to apply it, as a USB clock that does not settle.
    Setup(alsa::Error),
    Alsa(alsa::Error),
}

impl OpenError {
    pub(super) fn errno(&self) -> i32 {
        match self {
            Self::Never | Self::Format => 0,
            Self::Setup(e) | Self::Alsa(e) => e.errno(),
        }
    }
}

impl From<alsa::Error> for OpenError {
    fn from(e: alsa::Error) -> Self {
        Self::Alsa(e)
    }
}

/// An open `hw:` PCM.
pub(in crate::player) struct AlsaStream {
    pcm: PCM,
    layout: PcmLayout,
    /// 24 bits in the low end of a 32-bit word, where the engine puts them in the high one.
    low_24: bool,
    source_channels: usize,
    /// At least the source's: a mono one goes to the first two, the others stay silent.
    card_channels: usize,
    buffer_frames: u32,
    started: bool,
    /// Why the clock did not start, for the next look at the card.
    start_failure: Option<alsa::Error>,
    packed: Vec<u8>,
}

impl AlsaStream {
    pub(super) fn open(hw: HwPcm, start: &StreamStart) -> Result<Self, OpenError> {
        let name = format!("hw:{},{}", hw.card, hw.device);
        // Non-blocking: no call to a card that stops answering may hold the render thread.
        let pcm = PCM::new(&name, Direction::Playback, true)?;
        let rate = start.sample_rate;
        let (layout, low_24, channels, buffer_frames) = {
            let hw = HwParams::any(&pcm)?;
            hw.set_access(Access::RWInterleaved)?;
            let takes = |(format, ..): &(Format, PcmLayout, bool)| hw.test_format(*format).is_ok();
            if hw.get_channels_max()? < 2 || !SHAPES.iter().any(takes) {
                return Err(OpenError::Never);
            }
            // Not the exact call: it refuses a divided clock that is a fraction off 44100.
            if hw.set_rate_near(rate, ValueOr::Nearest)? != rate {
                return Err(OpenError::Format);
            }
            let channels = hw.set_channels_near(start.channels)?;
            if channels < start.channels {
                return Err(OpenError::Format);
            }
            let (format, layout, low_24) =
                SHAPES.into_iter().find(takes).ok_or(OpenError::Format)?;
            hw.set_format(format)?;
            hw.set_period_size_near(i64::from(rate / PERIODS_PER_SEC), ValueOr::Nearest)?;
            hw.set_buffer_size_near(i64::from(rate / BUFFERS_PER_SEC))?;
            pcm.hw_params(&hw).map_err(|e| match e.errno() {
                libc::ENODEV | libc::EBUSY => OpenError::Alsa(e),
                _ => OpenError::Setup(e),
            })?;
            let buffer = hw.get_buffer_size()?;
            crate::vprintln!(
                "[ALSA]   {name} opened: {rate}Hz/{channels}ch {format:?}, {} frames per wake, {buffer} in all",
                hw.get_period_size()?
            );
            (layout, low_24, channels, buffer as u32)
        };
        {
            let sw = pcm.sw_params_current()?;
            // The card must not start on its own: the engine starts the clock.
            sw.set_start_threshold(sw.get_boundary()?)?;
            pcm.sw_params(&sw)?;
        }
        Ok(Self {
            pcm,
            layout,
            low_24,
            source_channels: start.channels as usize,
            card_channels: channels as usize,
            buffer_frames,
            started: false,
            start_failure: None,
            packed: Vec::new(),
        })
    }

    /// A USB card pulled out fails its calls with other errors before the kernel declares it gone.
    /// Read as faults, they would move the music to the speakers.
    fn failure(&self, e: alsa::Error) -> EndpointFailure {
        let deadline = Instant::now() + UNPLUG_WAIT;
        while e.errno() != libc::ENODEV && self.pcm.state() != State::Disconnected {
            if Instant::now() >= deadline {
                return EndpointFailure::Broken(e.to_string());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        EndpointFailure::Lost(e.to_string())
    }

    /// A buffer that ran dry and a wake from sleep both stop the PCM. Prepared again it is empty,
    /// and the next write restarts it.
    fn revive(&self, e: alsa::Error) -> Result<(), EndpointFailure> {
        if e.errno() == libc::ENODEV {
            return Err(self.failure(e));
        }
        crate::vprintln!("[ALSA]   restarted after: {e}");
        self.pcm.prepare().map_err(|e| self.failure(e))
    }

    /// The engine's frames as the card stores them.
    fn pack(&mut self, data: &[u8]) {
        let sample = self.layout.bytes_per_sample();
        let copies = match (self.source_channels, self.card_channels) {
            (1, 2..) => 2,
            _ => 1,
        };
        let silent = (self.card_channels - self.source_channels * copies) * sample;
        self.packed.clear();
        for frame in data.chunks_exact(sample * self.source_channels) {
            for _ in 0..copies {
                if self.low_24 {
                    for word in frame.as_chunks::<4>().0 {
                        let low = i32::from_le_bytes(*word) >> 8;
                        self.packed.extend_from_slice(&low.to_le_bytes());
                    }
                } else {
                    self.packed.extend_from_slice(frame);
                }
            }
            self.packed.resize(self.packed.len() + silent, 0);
        }
    }
}

impl ExclusiveStream for AlsaStream {
    fn layout(&self) -> PcmLayout {
        self.layout
    }

    fn buffer_frames(&self) -> u32 {
        self.buffer_frames
    }

    fn wait(&mut self, timeout_ms: u32) {
        match self.pcm.state() {
            State::Running => {
                let _ = self.pcm.wait(Some(timeout_ms));
            }
            // Ran dry: the look at the free room that follows restarts it.
            State::XRun => {}
            // A stopped PCM with room is ready at once, and the render loop would spin.
            _ => std::thread::sleep(Duration::from_millis(timeout_ms.into())),
        }
    }

    fn free_frames(&mut self) -> Result<usize, EndpointFailure> {
        if let Some(e) = self.start_failure.take() {
            return Err(self.failure(e));
        }
        // In these states the count below freezes without error: the wait would never end.
        let stopped = match self.pcm.state() {
            State::Disconnected => libc::ENODEV,
            State::Suspended => libc::ESTRPIPE,
            // A stop that could not prepare it again.
            State::Setup => libc::EBADFD,
            _ => 0,
        };
        if stopped != 0 {
            self.revive(alsa::Error::new("snd_pcm_state", stopped))?;
            return Ok(self.buffer_frames as usize);
        }
        match self.pcm.avail_update() {
            // More than the buffer when it ran dry between two updates.
            Ok(frames) => Ok((frames as usize).min(self.buffer_frames as usize)),
            Err(e) => {
                self.revive(e)?;
                Ok(self.buffer_frames as usize)
            }
        }
    }

    fn write(&mut self, data: &[u8]) -> Result<(), EndpointFailure> {
        let as_is = !self.low_24 && self.source_channels == self.card_channels;
        if !as_is {
            self.pack(data);
        }
        let bytes = if as_is { data } else { &self.packed };
        // Bound first: the crate panics on a second `io_bytes` while the first one lives.
        let written = self.pcm.io_bytes().writei(bytes);
        if let Err(e) = written {
            self.revive(e)?;
            if let Err(e) = self.pcm.io_bytes().writei(bytes) {
                crate::vprintln!("[ALSA]   write error: {e}");
            }
        }
        if self.started && self.pcm.state() == State::Prepared {
            self.start();
        }
        Ok(())
    }

    fn start(&mut self) {
        self.started = true;
        // A full buffer on a stopped clock never asks for more: unsaid, the music would freeze.
        self.start_failure = self.pcm.start().err();
    }

    /// Prepared at once: a PCM only stopped refuses every write.
    fn stop(&mut self) {
        self.started = false;
        self.start_failure = None;
        let _ = self.pcm.drop();
        let _ = self.pcm.prepare();
    }

    /// The stop has emptied it.
    fn flush(&mut self) {}

    fn play_out(&mut self) {
        let _ = self.pcm.drain();
        // Polled for twice the buffer asked for at most: a card that stops answering would
        // drain for ever.
        let deadline = Instant::now() + Duration::from_secs(1) / BUFFERS_PER_SEC * 2;
        while self.pcm.state() == State::Draining && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}
