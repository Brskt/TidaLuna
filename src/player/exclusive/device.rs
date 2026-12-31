use super::pcm::PcmLayout;
use super::{EndpointFailure, ExclusiveEvent, StreamStart};

/// The output device as the system's sound API gives it, held for as long as the render thread
/// runs. Built on that thread and never moved: a COM object may not be.
pub(in crate::player) trait ExclusiveDevice: Sized {
    type Stream: ExclusiveStream;

    /// `device_id`: the name the player selected, or a default-device sentinel. Whatever the
    /// render thread needs from the system is set up here too.
    fn connect(device_id: &str) -> Result<Self, ExclusiveEvent>;

    /// Take the device at the stream's own rate. The caller has dropped the stream it held: an
    /// exclusive one owns the device. On failure, the one event that says why.
    fn open(&mut self, start: &StreamStart) -> Result<Self::Stream, ExclusiveEvent>;

    /// The stream is dropped and none is expected soon: whatever else keeps the device from other
    /// programs goes too. The next `open` takes it again.
    fn release(&mut self) {}
}

/// An open exclusive stream. Its clock is stopped until `start`; dropping it closes the device.
pub(in crate::player) trait ExclusiveStream {
    fn layout(&self) -> PcmLayout;

    /// The device buffer in frames: the most `free_frames` can report.
    fn buffer_frames(&self) -> u32;

    /// Block until the device wants audio, `timeout_ms` at most. With the clock stopped nothing
    /// drains, and the whole timeout is spent: the render loop paces itself on it.
    fn wait(&mut self, timeout_ms: u32);

    fn free_frames(&mut self) -> Result<usize, EndpointFailure>;

    /// Asked while paused, when nothing else touches the device: `Err` once it is gone. A system
    /// that tells the player of the loss another way needs no answer here.
    fn check(&mut self) -> Result<(), EndpointFailure> {
        Ok(())
    }

    /// Queue whole frames, no more than `free_frames` reported. `Err` ends the stream: a failure
    /// the device survives is logged and costs that audio alone.
    fn write(&mut self, data: &[u8]) -> Result<(), EndpointFailure>;

    fn start(&mut self);

    /// Stop the clock. A `write` then `start` must work from there, flushed or not.
    fn stop(&mut self);

    /// Drop what is queued, on a stopped clock.
    fn flush(&mut self);

    /// Block until the end of the track is heard and a `stop` cuts none of it.
    fn play_out(&mut self);
}
