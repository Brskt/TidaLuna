use super::super::seek_epoch::SeekEpoch;
use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU64, Ordering::Relaxed};

use super::mixer::{CrossfadeLink, OutputGain, build_cpal_callback};
use super::{STREAM_ERR_DEFAULT_GONE, STREAM_ERR_DEVICE_LOST, STREAM_ERR_UNKNOWN};
#[cfg(target_os = "linux")]
use crate::player::pulse;
use crate::player::{AudioDevice, DeviceErrorKind};

/// What the ring between the decoder and the output holds.
const RING_SECS: usize = 2;

/// What a cpal stream error says about the output it came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player::thread) enum StreamFault {
    /// The OS moved a default-following stream to the new default; the stream lives on.
    Rerouted,
    /// The default changed to nothing: no output is left to follow.
    DefaultGone,
    /// The stream's own device is gone or its stream invalidated.
    Lost,
    /// The ring of the card ran dry: cpal restarts the stream by itself.
    Underrun,
    Unknown,
}

/// cpal's own rule since its PR #1350 (`default_device_change_error`), which the pinned rev
/// predates: a default change with no default left is no reroute. `default_exists` is asked
/// only then.
pub(in crate::player::thread) fn classify_stream_error(
    kind: cpal::ErrorKind,
    default_exists: impl FnOnce() -> bool,
) -> StreamFault {
    match kind {
        cpal::ErrorKind::DeviceNotAvailable | cpal::ErrorKind::StreamInvalidated => {
            StreamFault::Lost
        }
        cpal::ErrorKind::DeviceChanged if default_exists() => StreamFault::Rerouted,
        cpal::ErrorKind::DeviceChanged => StreamFault::DefaultGone,
        cpal::ErrorKind::Xrun => StreamFault::Underrun,
        _ => StreamFault::Unknown,
    }
}

/// Hand a fault to the player thread's next drain. A stronger fault is never overwritten: the
/// lost default's own render error follows it by milliseconds, as an unknown one.
pub(in crate::player::thread) fn record_stream_fault(flag: &AtomicU8, fault: StreamFault) {
    let code = match fault {
        StreamFault::Rerouted | StreamFault::Underrun => return,
        StreamFault::DefaultGone => STREAM_ERR_DEFAULT_GONE,
        StreamFault::Lost => STREAM_ERR_DEVICE_LOST,
        StreamFault::Unknown => STREAM_ERR_UNKNOWN,
    };
    flag.fetch_max(code, Relaxed);
}

/// Why an output would not open, as cpal's build error tells it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player::thread) enum OpenFailure {
    Format,
    Gone,
    Busy,
    Other,
}

impl OpenFailure {
    /// What the listener hears: only a refused format says "format".
    pub(in crate::player::thread) fn device_error(self) -> DeviceErrorKind {
        match self {
            Self::Format => DeviceErrorKind::FormatNotSupported,
            Self::Gone => DeviceErrorKind::NotFound,
            Self::Busy => DeviceErrorKind::Locked,
            Self::Other => DeviceErrorKind::Unknown,
        }
    }
}

/// Read a failed open from cpal's error kind.
pub(in crate::player::thread) fn classify_open_error(kind: cpal::ErrorKind) -> OpenFailure {
    match kind {
        cpal::ErrorKind::UnsupportedConfig => OpenFailure::Format,
        cpal::ErrorKind::DeviceNotAvailable => OpenFailure::Gone,
        cpal::ErrorKind::DeviceBusy => OpenFailure::Busy,
        _ => OpenFailure::Other,
    }
}

/// Whether the OS has a default output right now. Only WASAPI reports a lost default as a
/// default change; CoreAudio sends `DeviceNotAvailable` there and ALSA sends neither.
pub(in crate::player::thread) fn default_output_exists() -> bool {
    #[cfg(target_os = "windows")]
    {
        cpal::default_host().default_output_device().is_some()
    }
    #[cfg(not(target_os = "windows"))]
    {
        true
    }
}

/// cpal's WASAPI panics on endpoint calls Microsoft documents as fallible (`Item`, `GetDataFlow`,
/// `OpenPropertyStore`), and hotplug reaches them while endpoints come and go. Read as the error
/// cpal would return; drop once the pinned cpal rev returns one there.
fn without_cpal_panic<T>(failed: T, read: impl FnOnce() -> T) -> T {
    std::panic::catch_unwind(std::panic::AssertUnwindSafe(read)).unwrap_or(failed)
}

/// True when `id` selects the OS default device rather than a specific one:
/// `"default"` (the device-list entry) and `"auto"` (selectSystemDevice) are aliases.
pub(crate) fn is_default_selector(id: &str) -> bool {
    id == "default" || id == "auto"
}

pub(in crate::player) fn find_output_device(device_id: &str) -> Option<cpal::Device> {
    let host = cpal::default_host();
    // A default selector maps to the OS default without enumerating.
    if is_default_selector(device_id) {
        return host.default_output_device();
    }

    without_cpal_panic(None, || {
        host.output_devices().ok()?.find(|d| {
            d.description()
                .ok()
                .map(|desc| desc.name() == device_id)
                .unwrap_or(false)
        })
    })
}

/// What the outputs are listed and picked from. On Linux it remembers what the server listed.
#[derive(Default)]
pub(in crate::player::thread) struct Outputs {
    #[cfg(target_os = "linux")]
    pub(in crate::player::thread) server: pulse::Directory,
}

impl Outputs {
    pub(in crate::player::thread) fn list(&mut self) -> Vec<AudioDevice> {
        let mut devices = vec![AudioDevice {
            controllable_volume: true,
            id: "default".to_string(),
            name: "System Default".to_string(),
            r#type: Some("systemDefault".to_string()),
        }];

        #[cfg(target_os = "linux")]
        if let Some(sinks) = self.server.sinks() {
            devices.extend(sinks.iter().map(|sink| AudioDevice {
                controllable_volume: true,
                id: sink.name.clone(),
                name: sink.label.clone(),
                r#type: None,
            }));
            return devices;
        }

        let host = cpal::default_host();
        let names = without_cpal_panic(None, || {
            let outputs = host.output_devices().ok()?;
            Some(
                outputs
                    .filter_map(|device| device.description().ok())
                    .map(|desc| desc.name().to_string())
                    .collect::<Vec<_>>(),
            )
        });
        for name in names.into_iter().flatten() {
            devices.push(AudioDevice {
                controllable_volume: true,
                id: name.clone(),
                name,
                r#type: None,
            });
        }

        devices
    }

    pub(in crate::player::thread) fn resolve(
        &mut self,
        device_id: Option<&str>,
    ) -> Option<OutputDevice> {
        #[cfg(target_os = "linux")]
        crate::player::alsa::wait_for_return(device_id);
        #[cfg(target_os = "linux")]
        if let Some(sinks) = self.server.sinks() {
            return pick_device(
                device_id,
                |id| server_output(sinks, id),
                || Some(OutputDevice::Server(None)),
            );
        }
        pick_device(device_id, find_output_device, || {
            cpal::default_host().default_output_device()
        })
        .map(OutputDevice::Cpal)
    }

    /// The name of the output a request id opens. Under a Linux sound server the default answers
    /// `default`, never the output behind it.
    #[cfg(not(target_os = "macos"))]
    pub(in crate::player::thread) fn resolved_name(&mut self, device_id: &str) -> Option<String> {
        output_device_name(&self.resolve(Some(device_id))?)
    }

    /// Whether the last list holds the output of this index; only the server's have one.
    pub(in crate::player::thread) fn holds(&self, index: u32) -> bool {
        #[cfg(target_os = "linux")]
        {
            self.server.holds(index)
        }
        #[cfg(not(target_os = "linux"))]
        {
            let _ = index;
            true
        }
    }

    /// Takes the output of a stream that died off the last list.
    pub(in crate::player::thread) fn forget(&mut self, index: u32) {
        #[cfg(target_os = "linux")]
        self.server.forget(index);
        #[cfg(not(target_os = "linux"))]
        let _ = index;
    }
}

/// What a stream is opened on.
pub(in crate::player::thread) enum OutputDevice {
    Cpal(cpal::Device),
    /// An output of the sound server; `None` is its default, which the server moves the stream
    /// along with.
    #[cfg(target_os = "linux")]
    Server(Option<pulse::Sink>),
}

pub(in crate::player::thread) enum OutputStream {
    Cpal(cpal::Stream),
    #[cfg(target_os = "linux")]
    Server(pulse::Playback),
}

impl OutputStream {
    pub(in crate::player::thread) fn play(&self) -> Result<(), cpal::Error> {
        match self {
            Self::Cpal(stream) => stream.play(),
            #[cfg(target_os = "linux")]
            Self::Server(stream) => {
                stream.play();
                Ok(())
            }
        }
    }

    pub(in crate::player::thread) fn pause(&self) -> Result<(), cpal::Error> {
        match self {
            Self::Cpal(stream) => stream.pause(),
            #[cfg(target_os = "linux")]
            Self::Server(stream) => {
                stream.pause();
                Ok(())
            }
        }
    }

    /// How long a sample handed over may still be on the server's side. Not read from a cpal
    /// stream: zero there, and the drain check waits `IDLE_POLL` alone.
    pub(in crate::player::thread) fn held(&self) -> std::time::Duration {
        match self {
            Self::Cpal(_) => std::time::Duration::ZERO,
            #[cfg(target_os = "linux")]
            Self::Server(stream) => stream.held(),
        }
    }

    /// The index of the named output it plays on. PipeWire keeps such a stream open and silent once
    /// the output goes, and reports nothing; cpal reports the loss itself.
    pub(in crate::player::thread) fn bound_to(&self) -> Option<u32> {
        match self {
            Self::Cpal(_) => None,
            #[cfg(target_os = "linux")]
            Self::Server(stream) => stream.sink(),
        }
    }
}

pub(in crate::player::thread) fn output_device_name(device: &OutputDevice) -> Option<String> {
    match device {
        OutputDevice::Cpal(device) => cpal_device_name(device),
        // Never the default's own output: a stream opened there by name stays there.
        #[cfg(target_os = "linux")]
        OutputDevice::Server(sink) => Some(
            sink.as_ref()
                .map_or_else(|| "default".to_string(), |sink| sink.name.clone()),
        ),
    }
}

fn cpal_device_name(device: &cpal::Device) -> Option<String> {
    without_cpal_panic(None, || {
        device.description().ok().map(|d| d.name().to_string())
    })
}

#[cfg(target_os = "linux")]
fn server_output(sinks: &[pulse::Sink], device_id: &str) -> Option<OutputDevice> {
    if is_default_selector(device_id) {
        return Some(OutputDevice::Server(None));
    }
    sinks
        .iter()
        .find(|sink| sink.name == device_id)
        .map(|sink| OutputDevice::Server(Some(sink.clone())))
}

/// The device a request opens: the OS default when nothing was asked, never in place of a named
/// device that is gone (the official engine answers `notFound` there, with no fallback).
pub(in crate::player::thread) fn pick_device<D>(
    device_id: Option<&str>,
    find: impl FnOnce(&str) -> Option<D>,
    default: impl FnOnce() -> Option<D>,
) -> Option<D> {
    match device_id {
        Some(id) => find(id),
        None => default(),
    }
}

pub(in crate::player::thread) struct OpenedStream {
    pub stream: OutputStream,
    pub producer: rtrb::Producer<f32>,
    pub rate: u32,
    pub channels: u16,
    pub epoch: Arc<SeekEpoch>,
    pub muted: Arc<AtomicBool>,
    pub mute_ack: Arc<AtomicBool>,
    pub stream_error: Arc<AtomicU8>,
    pub played_samples: Arc<AtomicU64>,
    /// Shared with the callback for the whole life of the stream. `attach` offers a slot
    /// (`Some` = new, NEVER "cancel": one cell for both made every fade release itself the tick
    /// after adoption), `cancel` is the one-shot that drops an adopted one, and `done` packs
    /// generation and origin sample in one word, so a fresh generation can never be read beside
    /// a stale origin.
    pub xfade: CrossfadeLink,
}

/// Choose a CPAL output buffer size.
///
/// On Linux (ALSA/PipeWire) the `Default` period can land at 10-20 ms,
/// which underruns easily under VM scheduling jitter. We query the device's
/// supported range and pick the power of two nearest to 100 ms, clamped into
/// that range. When the device does not advertise a range, we return `Default`.
#[cfg(target_os = "linux")]
fn preferred_buffer_size(device: &cpal::Device, rate: u32) -> cpal::BufferSize {
    let target = ((rate as usize * 100) / 1000).next_power_of_two() as u32;
    if let Ok(configs) = device.supported_output_configs() {
        for cfg in configs {
            if cfg.min_sample_rate() <= rate
                && rate <= cfg.max_sample_rate()
                && let cpal::SupportedBufferSize::Range { min, max } = cfg.buffer_size()
            {
                return cpal::BufferSize::Fixed(target.clamp(*min, *max));
            }
        }
    }
    cpal::BufferSize::Default
}

/// Build a cpal output stream for one `StreamConfig` and wire it to a fresh ring
/// buffer. The 5 control atomics are taken by `&Arc` and cloned in (a cpal
/// callback owns what it captures, and each call needs its own consumer/callback);
/// `rate`/`channels` are read back off `config`. Returns the build error; the caller may
/// ignore it (fall through to a fallback config) or log it.
fn open_with_config(
    device: &cpal::Device,
    config: &cpal::StreamConfig,
    gain: &OutputGain,
    epoch: &Arc<SeekEpoch>,
    muted: &Arc<AtomicBool>,
    mute_ack: &Arc<AtomicBool>,
    stream_error: &Arc<AtomicU8>,
    played_samples: &Arc<AtomicU64>,
) -> Result<OpenedStream, cpal::Error> {
    let ring_size = config.sample_rate as usize * config.channels as usize * RING_SECS;
    let (producer, consumer) = rtrb::RingBuffer::new(ring_size);

    let xfade = CrossfadeLink::new();

    let cb = build_cpal_callback(
        consumer,
        gain.clone(),
        epoch.clone(),
        muted.clone(),
        mute_ack.clone(),
        played_samples.clone(),
        xfade.clone(),
    );
    let err_flag = stream_error.clone();
    let stream = device.build_output_stream(
        *config,
        cb,
        move |err: cpal::Error| {
            let fault = classify_stream_error(err.kind(), default_output_exists);
            match fault {
                StreamFault::Rerouted => {
                    crate::vprintln!("[CPAL]   Auto-rerouted to new default device");
                }
                StreamFault::DefaultGone => {
                    crate::vprintln!("[CPAL]   Default output gone, none left: {err}");
                }
                StreamFault::Lost => crate::vprintln!("[CPAL]   Stream error (device lost): {err}"),
                StreamFault::Underrun => crate::vprintln!("[CPAL]   Underrun: {err}"),
                StreamFault::Unknown => crate::vprintln!("[CPAL]   Stream error: {err}"),
            }
            record_stream_fault(&err_flag, fault);
        },
        None,
    )?;
    Ok(OpenedStream {
        stream: OutputStream::Cpal(stream),
        producer,
        rate: config.sample_rate,
        channels: config.channels,
        epoch: epoch.clone(),
        muted: muted.clone(),
        mute_ack: mute_ack.clone(),
        stream_error: stream_error.clone(),
        played_samples: played_samples.clone(),
        xfade,
    })
}

/// Whether the output stream is pinned to the device's own rate for the life of the
/// device, instead of being reopened at each track's rate.
///
/// True where the device's reported default IS the rate the audio server runs: WASAPI shared
/// mode returns the endpoint's mix format, CoreAudio the device's live stream format. False on
/// Linux, where the sound server moves its own clock to a stream's rate when set up to, and
/// where the ALSA fallback reports a rate unrelated to that clock: aiming at either would stack
/// our conversion on the server's instead of replacing it.
pub(crate) const ENGINE_RATE_IS_PINNED: bool =
    cfg!(any(target_os = "windows", target_os = "macos"));

/// The two configurations to try, in order. The second is the fallback: the caller
/// still opens when a device refuses its own advertised default. `pinned` is read off
/// `ENGINE_RATE_IS_PINNED` by the caller rather than here, keeping both orderings
/// testable on any host.
fn attempt_order(source: (u32, u16), device_default: (u32, u16), pinned: bool) -> [(u32, u16); 2] {
    if pinned {
        [device_default, source]
    } else {
        [source, device_default]
    }
}

/// A named device gone between its lookup and this open reaches the same cpal panics.
pub(in crate::player::thread) fn open_output_stream(
    device: &OutputDevice,
    source_rate: u32,
    source_channels: u16,
    gain: &OutputGain,
) -> Result<OpenedStream, OpenFailure> {
    match device {
        OutputDevice::Cpal(device) => without_cpal_panic(Err(OpenFailure::Other), || {
            open_on_device(device, source_rate, source_channels, gain)
        }),
        #[cfg(target_os = "linux")]
        OutputDevice::Server(sink) => {
            open_on_server(sink.as_ref(), source_rate, source_channels, gain)
        }
    }
}

/// Always at the source's own format: the server converts what its output does not take.
#[cfg(target_os = "linux")]
fn open_on_server(
    sink: Option<&pulse::Sink>,
    rate: u32,
    channels: u16,
    gain: &OutputGain,
) -> Result<OpenedStream, OpenFailure> {
    let output = sink.map_or("the server's default", |sink| sink.name.as_str());
    let server = pulse::Server::connect(pulse::PLAYS).ok_or(OpenFailure::Gone)?;
    let epoch = Arc::new(SeekEpoch::default());
    let muted = Arc::new(AtomicBool::new(false));
    let mute_ack = Arc::new(AtomicBool::new(false));
    let stream_error = Arc::new(AtomicU8::new(0));
    let played_samples = Arc::new(AtomicU64::new(0));
    let xfade = CrossfadeLink::new();
    let (producer, consumer) =
        rtrb::RingBuffer::new(rate as usize * usize::from(channels) * RING_SECS);
    let mut fill = build_cpal_callback(
        consumer,
        gain.clone(),
        epoch.clone(),
        muted.clone(),
        mute_ack.clone(),
        played_samples.clone(),
        xfade.clone(),
    );
    // The mixer keeps cpal's signature and reads nothing of it.
    let unread = cpal::OutputCallbackInfo::new(cpal::OutputStreamTimestamp {
        callback: cpal::StreamInstant::ZERO,
        playback: cpal::StreamInstant::ZERO,
    });
    let err_flag = stream_error.clone();
    let stream = pulse::Playback::open(
        server,
        sink,
        rate,
        channels,
        move |data| fill(data, &unread),
        move |reason| {
            crate::vprintln!("[PULSE]  Stream lost: {reason}");
            record_stream_fault(&err_flag, StreamFault::Lost);
        },
    )
    .map_err(|e| {
        crate::vprintln!("[ERROR]  Failed to open a stream on {output}: {e}");
        classify_server_error(&e)
    })?;
    crate::vprintln!("[PULSE]  Opened on {output}: {rate}Hz/{channels}ch");
    Ok(OpenedStream {
        stream: OutputStream::Server(stream),
        producer,
        rate,
        channels,
        epoch,
        muted,
        mute_ack,
        stream_error,
        played_samples,
        xfade,
    })
}

/// Read a failed open from the server's answer.
#[cfg(target_os = "linux")]
fn classify_server_error(error: &pulseaudio::protocol::ProtocolError) -> OpenFailure {
    use pulseaudio::protocol::{ProtocolError, PulseError};
    match error {
        ProtocolError::ServerError(PulseError::NoEntity) | ProtocolError::Io(_) => {
            OpenFailure::Gone
        }
        ProtocolError::ServerError(PulseError::Invalid | PulseError::NotSupported) => {
            OpenFailure::Format
        }
        ProtocolError::ServerError(PulseError::Busy) => OpenFailure::Busy,
        _ => OpenFailure::Other,
    }
}

fn open_on_device(
    device: &cpal::Device,
    source_rate: u32,
    source_channels: u16,
    gain: &OutputGain,
) -> Result<OpenedStream, OpenFailure> {
    let epoch = Arc::new(SeekEpoch::default());
    let muted = Arc::new(AtomicBool::new(false));
    let mute_ack = Arc::new(AtomicBool::new(false));
    let stream_error = Arc::new(AtomicU8::new(0));
    let played_samples = Arc::new(AtomicU64::new(0));

    let dev_name = cpal_device_name(device).unwrap_or_else(|| "<unknown>".to_string());
    crate::vprintln!("[CPAL]   Device: {}", dev_name);

    // Read late, never cached: on macOS the device's nominal rate is a shared, mutable
    // setting another application can change between the query and the open.
    let default = device.default_output_config().ok();
    let source = (source_rate, source_channels);
    let candidates = match default {
        Some(ref d) => attempt_order(
            source,
            (d.sample_rate(), d.channels()),
            ENGINE_RATE_IS_PINNED,
        ),
        None => [source, source],
    };

    let mut last_err = None;
    for (i, &(rate, channels)) in candidates.iter().enumerate() {
        if i == 1 && candidates[0] == candidates[1] {
            break;
        }
        #[cfg(target_os = "linux")]
        let buffer_size = preferred_buffer_size(device, rate);
        #[cfg(not(target_os = "linux"))]
        let buffer_size = cpal::BufferSize::Default;
        let config = cpal::StreamConfig {
            channels,
            sample_rate: rate,
            buffer_size,
        };
        match open_with_config(
            device,
            &config,
            gain,
            &epoch,
            &muted,
            &mute_ack,
            &stream_error,
            &played_samples,
        ) {
            Ok(opened) => {
                if (rate, channels) == source {
                    crate::vprintln!("[CPAL]   Opened at source rate: {rate}Hz/{channels}ch");
                } else {
                    crate::vprintln!(
                        "[CPAL]   Opened at device rate: {rate}Hz/{channels}ch (source {}Hz, resampling here)",
                        source_rate
                    );
                }
                return Ok(opened);
            }
            Err(e) => {
                crate::vprintln!("[CPAL]   Rejected {rate}Hz/{channels}ch: {e}");
                last_err = Some(e);
            }
        }
    }

    // The last attempt's error names the failure: the loop always makes one.
    Err(last_err.map_or(OpenFailure::Other, |e| {
        crate::vprintln!("[ERROR]  Failed to open cpal stream: {e}");
        classify_open_error(e.kind())
    }))
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/output/stream.rs"]
mod tests;
