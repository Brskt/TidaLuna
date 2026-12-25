use super::{Server, Sink, identity};
use pulseaudio::protocol::stream::{BufferAttr, StreamFlags};
use pulseaudio::protocol::{
    self, ChannelMap, ChannelPosition, Command, ProtocolError, SampleFormat, SampleSpec,
};
use std::ffi::CString;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::os::unix::net::UnixStream;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::thread::JoinHandle;
use std::time::Duration;

/// How much audio the server is to hold for a stream, its output's latency included. The feed
/// thread can be late by about half of it, less the graph's period. A held time past `IDLE_POLL`
/// makes the drain check wait one more poll between two tracks.
const TARGET_MS: u32 = 240;

/// How much the server asks for at a time. PulseAudio derives its output's latency from it: half
/// of what is left of the target without two of these.
const REQUEST_MS: u32 = 24;

/// One stream on its own connection and thread. Dropping it joins the thread, and closing the
/// connection is what ends the stream on the server.
pub(in crate::player) struct Playback {
    sink: Option<u32>,
    wanted: Arc<Wanted>,
    /// In microseconds, what the server last said it holds.
    held_usec: Arc<AtomicU64>,
    wake: UnixStream,
    thread: Option<JoinHandle<()>>,
}

#[derive(Default)]
struct Wanted {
    playing: AtomicBool,
    closed: AtomicBool,
}

impl Playback {
    /// Opens paused, on `sink` or on the server's default, which the server then moves the stream
    /// along with. `fill` hands over the samples. `lost` hears once, on the stream's own thread,
    /// that the server ended it or went. PulseAudio ends a stream whose named output goes.
    pub(in crate::player) fn open(
        mut server: Server,
        sink: Option<&Sink>,
        rate: u32,
        channels: u16,
        fill: impl FnMut(&mut [f32]) + Send + 'static,
        lost: impl FnOnce(&str) + Send + 'static,
    ) -> Result<Self, ProtocolError> {
        let sink_name = sink
            .map(|sink| CString::new(sink.name.as_str()))
            .transpose()
            .map_err(|e| ProtocolError::Invalid(e.to_string()))?;
        let channel_map = channel_map(channels).ok_or(ProtocolError::ServerError(
            protocol::PulseError::NotSupported,
        ))?;
        let frame = usize::from(channels) * size_of::<f32>();
        let request = rate * REQUEST_MS / 1000 * frame as u32;
        let opened: protocol::CreatePlaybackStreamReply = server.ask(
            &Command::CreatePlaybackStream(protocol::PlaybackStreamParams {
                sample_spec: SampleSpec {
                    format: SampleFormat::Float32Le,
                    channels: channel_map.num_channels(),
                    sample_rate: rate,
                },
                channel_map,
                buffer_attr: BufferAttr {
                    max_length: u32::MAX,
                    target_length: request * (TARGET_MS / REQUEST_MS),
                    pre_buffering: u32::MAX,
                    minimum_request_length: request,
                    ..Default::default()
                },
                flags: StreamFlags {
                    start_corked: true,
                    adjust_latency: true,
                    // Else the server moves a named output's music to another one when it goes:
                    // headphones pulled out would sound on the speakers.
                    no_move: sink.is_some(),
                    ..Default::default()
                },
                sink_name,
                props: identity(),
                ..Default::default()
            }),
        )?;
        // The reply's index is the sink linked, newer than the list's if the output was made again
        // since. Under another name it is a filter or a fallback: the list's then stands.
        let sink = sink.map(|asked| match &opened.sink_name {
            Some(name) if name.to_bytes() == asked.name.as_bytes() => opened.sink_index,
            _ => asked.index,
        });
        let (wake, woken) = UnixStream::pair()?;
        woken.set_nonblocking(true)?;
        let wanted = Arc::new(Wanted::default());
        let held_usec = Arc::new(AtomicU64::new(0));
        let mut feed = Feed {
            server,
            channel: opened.channel,
            rate,
            frame,
            held_usec: held_usec.clone(),
            owed: opened.requested_bytes as usize,
            corked: true,
            wanted: wanted.clone(),
            woken,
            fill,
            samples: Vec::new(),
            message: Vec::new(),
        };
        feed.note_held(&opened.buffer_attr, opened.stream_latency);
        let thread = std::thread::Builder::new()
            .name("pulse-playback".into())
            .spawn(move || {
                let ended = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| feed.run()));
                match ended {
                    Ok(Ok(())) => {}
                    Ok(Err(reason)) => lost(&reason.to_string()),
                    Err(_) => lost("its thread panicked"),
                }
            })?;
        Ok(Self {
            sink,
            wanted,
            held_usec,
            wake,
            thread: Some(thread),
        })
    }

    /// The index of the output it was opened on by name, `None` on the default.
    pub(in crate::player) fn sink(&self) -> Option<u32> {
        self.sink
    }

    /// How long a sample handed over may still be on the server's side: its queue and its
    /// output's latency.
    pub(in crate::player) fn held(&self) -> Duration {
        Duration::from_micros(self.held_usec.load(Relaxed))
    }

    pub(in crate::player) fn play(&self) {
        self.wanted.playing.store(true, Relaxed);
        self.wake();
    }

    pub(in crate::player) fn pause(&self) {
        self.wanted.playing.store(false, Relaxed);
        self.wake();
    }

    fn wake(&self) {
        // Fails only once the thread is gone.
        let _ = (&self.wake).write(&[0]);
    }
}

impl Drop for Playback {
    fn drop(&mut self) {
        self.wanted.closed.store(true, Relaxed);
        self.wake();
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

struct Feed<F> {
    server: Server,
    channel: u32,
    rate: u32,
    /// Bytes in one sample of every channel.
    frame: usize,
    /// Bytes the server asked for and has not been sent.
    owed: usize,
    corked: bool,
    wanted: Arc<Wanted>,
    woken: UnixStream,
    fill: F,
    samples: Vec<f32>,
    message: Vec<u8>,
    held_usec: Arc<AtomicU64>,
}

impl<F: FnMut(&mut [f32])> Feed<F> {
    /// Returns once the stream is closed, or with what ended it.
    fn run(&mut self) -> Result<(), ProtocolError> {
        loop {
            if self.wanted.closed.load(Relaxed) {
                return Ok(());
            }
            let playing = self.wanted.playing.load(Relaxed);
            if playing == self.corked {
                self.server
                    .send(&Command::CorkPlaybackStream(protocol::CorkStreamParams {
                        channel: self.channel,
                        cork: !playing,
                    }))?;
                self.corked = !playing;
            }
            // A paused stream is not filled: the decoder may not have started, and its silence
            // would be heard before the track.
            if playing {
                self.send_samples()?;
            }
            self.wait()?;
        }
    }

    fn send_samples(&mut self) -> Result<(), ProtocolError> {
        let bytes = self.owed - self.owed % self.frame;
        if bytes == 0 {
            return Ok(());
        }
        self.samples.resize(bytes / size_of::<f32>(), 0.0);
        (self.fill)(&mut self.samples);
        self.message.clear();
        protocol::write_descriptor(
            &mut self.message,
            &protocol::Descriptor {
                length: bytes as u32,
                channel: self.channel,
                offset: 0,
                flags: protocol::DescriptorFlags::empty(),
            },
        )?;
        for sample in &self.samples {
            self.message.extend_from_slice(&sample.to_le_bytes());
        }
        self.server.write(&self.message)?;
        self.owed -= bytes;
        Ok(())
    }

    /// Waits for the server or for a wake, and takes in all that came.
    fn wait(&mut self) -> Result<(), ProtocolError> {
        let readable = |fd| libc::pollfd {
            fd,
            events: libc::POLLIN,
            revents: 0,
        };
        let mut fds = [
            readable(self.server.socket().as_raw_fd()),
            readable(self.woken.as_raw_fd()),
        ];
        // SAFETY: `fds` holds two live descriptors for the whole call.
        if unsafe { libc::poll(fds.as_mut_ptr(), 2, -1) } < 0 {
            let error = std::io::Error::last_os_error();
            return match error.kind() {
                std::io::ErrorKind::Interrupted => Ok(()),
                _ => Err(error.into()),
            };
        }
        if fds[1].revents != 0 {
            // Every wake at once: what each one was for is read from `wanted`.
            let _ = (&self.woken).read(&mut [0; 64]);
        }
        if fds[0].revents != 0 {
            self.take_message()?;
            while self.server.has_buffered() {
                self.take_message()?;
            }
        }
        Ok(())
    }

    fn take_message(&mut self) -> Result<(), ProtocolError> {
        match self.server.next()? {
            Some(Command::Request(request)) => self.owed += request.length as usize,
            // The server changes what it holds with its graph's period and with its output.
            Some(Command::PlaybackBufferAttrChanged(changed)) => {
                self.note_held(&changed.buffer_attr, changed.sink_input_latency);
            }
            Some(Command::PlaybackStreamMoved(moved)) => {
                self.note_held(&moved.buffer_attr, moved.configured_sink_latency);
            }
            Some(Command::PlaybackStreamKilled(_)) => {
                return Err(ProtocolError::ServerError(protocol::PulseError::Killed));
            }
            Some(Command::Error(error)) => return Err(ProtocolError::ServerError(error)),
            _ => {}
        }
        Ok(())
    }

    fn note_held(&self, attr: &BufferAttr, latency_usec: u64) {
        let frames = u64::from(attr.target_length) / self.frame as u64;
        let queued = frames * 1_000_000 / u64::from(self.rate);
        self.held_usec.store(queued + latency_usec, Relaxed);
    }
}

/// Where each channel of a track plays, in the order FLAC and AAC decode to; `None` past 7.1.
fn channel_map(channels: u16) -> Option<ChannelMap> {
    use ChannelPosition::{
        FrontCenter, FrontLeft, FrontRight, Lfe, Mono, RearCenter, RearLeft, RearRight, SideLeft,
        SideRight,
    };
    let positions: &[ChannelPosition] = match channels {
        1 => &[Mono],
        2 => &[FrontLeft, FrontRight],
        3 => &[FrontLeft, FrontRight, FrontCenter],
        4 => &[FrontLeft, FrontRight, RearLeft, RearRight],
        5 => &[FrontLeft, FrontRight, FrontCenter, RearLeft, RearRight],
        6 => &[FrontLeft, FrontRight, FrontCenter, Lfe, RearLeft, RearRight],
        7 => &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            RearCenter,
            SideLeft,
            SideRight,
        ],
        8 => &[
            FrontLeft,
            FrontRight,
            FrontCenter,
            Lfe,
            RearLeft,
            RearRight,
            SideLeft,
            SideRight,
        ],
        _ => return None,
    };
    Some(ChannelMap::new(positions.iter().copied()))
}
