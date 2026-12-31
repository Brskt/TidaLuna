use cpal::traits::DeviceTrait;

use wasapi::{
    AudioClient, DeviceEnumerator, DeviceState, Direction, SampleType, StreamMode, WasapiError,
    WaveFormat, calculate_period_100ns,
};
use windows::Win32::Media::Audio::{
    AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED, AUDCLNT_E_DEVICE_IN_USE, AUDCLNT_E_DEVICE_INVALIDATED,
    AUDCLNT_E_ENDPOINT_CREATE_FAILED, AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED,
};

use super::device::WasapiStream;
use super::fault::hresult;
use crate::player::exclusive::pcm::PcmLayout;
use crate::player::exclusive::render::timed_endpoint;
use crate::player::exclusive::{EndpointFailure, ExclusiveEvent, StreamStart};
use crate::player::thread::output::{find_output_device, is_default_selector};

fn negotiate_format(
    sample_rate: u32,
    channels: u32,
    source_bps: u32,
) -> Vec<(WaveFormat, PcmLayout, String)> {
    let sr = sample_rate as usize;
    let ch = channels as usize;
    let bps = source_bps as usize;

    let channel_mask = wasapi::make_channelmasks(ch).first().copied();

    // Each candidate carries a "container/valid type" label for the negotiation
    // logs to identify exactly which shape a driver accepted or rejected.
    let mut candidates = Vec::new();

    // Priority 1: 32-bit container with source valid bits (integer)
    candidates.push((
        WaveFormat::new(32, bps.min(32), SampleType::Int, sr, ch, channel_mask),
        PcmLayout::Int32,
        format!("32c/{}v Int", bps.min(32)),
    ));
    // Priority 2: 24-bit packed, the only container some drivers accept at 24 bits
    candidates.push((
        WaveFormat::new(24, 24, SampleType::Int, sr, ch, channel_mask),
        PcmLayout::Int24,
        "24c/24v Int".to_string(),
    ));
    // Priority 3: 32-bit float, which holds 24 bits whole
    candidates.push((
        WaveFormat::new(32, 32, SampleType::Float, sr, ch, channel_mask),
        PcmLayout::Float32,
        "32c/32v Float".to_string(),
    ));
    // Priority 4: 16-bit. Last because it truncates a deeper source and the digital gain
    candidates.push((
        WaveFormat::new(16, 16, SampleType::Int, sr, ch, channel_mask),
        PcmLayout::Int16,
        "16c/16v Int".to_string(),
    ));

    candidates
}

/// 20ms exclusive period: the 10ms minimum leaves no scheduling slack (one
/// late wake underruns), and music tolerates the extra latency. The
/// BUFFER_SIZE_NOT_ALIGNED retry below realigns if the driver needs it.
fn exclusive_period(sample_rate: u32) -> i64 {
    const EXCLUSIVE_PERIOD_MS: i64 = 20;
    let sr = i64::from(sample_rate);
    let frames_per_period = sr * EXCLUSIVE_PERIOD_MS / 1000;
    calculate_period_100ns(frames_per_period, sr)
}

pub(super) fn init_exclusive_client(
    device_id: &str,
) -> Result<(DeviceEnumerator, wasapi::Device), ExclusiveEvent> {
    let failed = ExclusiveEvent::InitFailed;
    let enumerator =
        DeviceEnumerator::new().map_err(|e| failed(format!("DeviceEnumerator: {e}")))?;

    // "auto"/"default"/empty are the default-device sentinels: resolve them to the OS default
    // render endpoint instead of a literal device-name lookup.
    let device = if is_default_selector(device_id) || device_id.is_empty() {
        enumerator
            .get_default_device(Direction::Render)
            .map_err(|e| failed(format!("default device: {e}")))?
    } else {
        // `device_id` is cpal's device name: FriendlyName, or DeviceDesc when a driver
        // sets none. Letting cpal resolve it and opening its endpoint id picks the device
        // the shared path would, which matching either property does not guarantee.
        let endpoint = find_output_device(device_id)
            .and_then(|d| d.id().ok())
            .ok_or_else(|| {
                ExclusiveEvent::DeviceNotFound(format!("device '{device_id}': not found"))
            })?;
        enumerator
            .get_device(&endpoint.1)
            .map_err(|e| failed(format!("device '{device_id}': {e}")))?
    };

    Ok((enumerator, device))
}

/// Why no exclusive stream opened. The variant is the decision the player acts on; nothing
/// re-reads error text to recover it.
enum OpenFailure {
    /// AUDCLNT_E_DEVICE_IN_USE: another process holds the endpoint. Transient.
    InUse(WasapiError),
    /// AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED: the Windows toggle is off. Every candidate
    /// says the same, and probing stops.
    ExclusiveDisabled(WasapiError),
    /// Every candidate was refused: this track's format has no exclusive shape.
    NoFormat,
    /// The call reported the device gone and the endpoint is not Active.
    Gone(WasapiError),
    /// Any other failure, with the step that raised it.
    Other {
        step: &'static str,
        error: WasapiError,
    },
}

impl OpenFailure {
    /// The one event this failure becomes. `stream_id` only scopes `NoFormat`.
    fn into_event(self, stream_id: u32) -> ExclusiveEvent {
        match self {
            Self::InUse(e) => ExclusiveEvent::DeviceLocked(e.to_string()),
            // Per-track: exclusive itself works for other rates. The track plays shared and
            // exclusive stays on, unlike the device-wide ExclusiveModeNotAllowed.
            Self::NoFormat => ExclusiveEvent::FormatUnsupported { stream_id },
            Self::ExclusiveDisabled(e) => ExclusiveEvent::ModeDisabled(e.to_string()),
            Self::Gone(e) => {
                ExclusiveEvent::EndpointFailed(EndpointFailure::GoneAtOpen(e.to_string()))
            }
            Self::Other { step, error } => ExclusiveEvent::InitFailed(format!("{step}: {error}")),
        }
    }
}

impl std::fmt::Display for OpenFailure {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InUse(e) => write!(f, "device in use: {e}"),
            Self::ExclusiveDisabled(e) => write!(f, "exclusive mode not allowed: {e}"),
            Self::NoFormat => f.write_str("no compatible exclusive format found"),
            Self::Gone(e) => write!(f, "device gone: {e}"),
            Self::Other { step, error } => write!(f, "{step}: {error}"),
        }
    }
}

/// What a refused `initialize` means for the candidate loop. Applied to the first refusal and
/// to the realigned retry's.
enum InitVerdict {
    /// The driver wants another buffer size: retry once at the size it reports.
    Realign(WasapiError),
    Abort(OpenFailure),
    /// This candidate only: log it and try the next.
    Refused(WasapiError),
}

fn judge_init(e: WasapiError) -> InitVerdict {
    match hresult(&e) {
        Some(AUDCLNT_E_BUFFER_SIZE_NOT_ALIGNED) => InitVerdict::Realign(e),
        Some(AUDCLNT_E_DEVICE_IN_USE) => InitVerdict::Abort(OpenFailure::InUse(e)),
        Some(AUDCLNT_E_EXCLUSIVE_MODE_NOT_ALLOWED) => {
            InitVerdict::Abort(OpenFailure::ExclusiveDisabled(e))
        }
        _ => InitVerdict::Refused(e),
    }
}

/// The two codes an unplug or a disable raises at open. A driver that cannot configure one
/// candidate returns them too; only an endpoint that is not Active makes them a loss.
fn gone_at_open(device: &wasapi::Device, e: &WasapiError) -> bool {
    matches!(
        hresult(e),
        Some(AUDCLNT_E_DEVICE_INVALIDATED | AUDCLNT_E_ENDPOINT_CREATE_FAILED)
    ) && !matches!(device.get_state(), Ok(DeviceState::Active))
}

/// A failed open step: gone when the code says so and the endpoint confirms it.
fn failed_at(device: &wasapi::Device, step: &'static str, error: WasapiError) -> OpenFailure {
    if gone_at_open(device, &error) {
        OpenFailure::Gone(error)
    } else {
        OpenFailure::Other { step, error }
    }
}

/// A candidate the driver refused: logged and skipped, unless the endpoint itself is gone.
fn refusal(device: &wasapi::Device, e: WasapiError) -> Result<WasapiError, OpenFailure> {
    if gone_at_open(device, &e) {
        Err(OpenFailure::Gone(e))
    } else {
        Ok(e)
    }
}

/// Logs the abort the loop ends on and hands the failure back.
fn abort(failure: OpenFailure, label: &str, untried: usize) -> OpenFailure {
    match &failure {
        OpenFailure::InUse(e) => {
            crate::vprintln!(
                "[WASAPI] Device in use on {label}, {untried} candidate(s) left untried: {e}"
            );
        }
        OpenFailure::ExclusiveDisabled(e) => {
            crate::vprintln!(
                "[WASAPI] Exclusive mode disabled for this device in Windows \
                 (Sound > device > Advanced > Allow exclusive control), on {label}: {e}"
            );
        }
        OpenFailure::Gone(e) => {
            crate::vprintln!(
                "[WASAPI] Device gone on {label}, {untried} candidate(s) left untried: {e}"
            );
        }
        OpenFailure::NoFormat | OpenFailure::Other { .. } => {}
    }
    failure
}

fn finish_open(
    device: &wasapi::Device,
    audio_client: AudioClient,
    wave_fmt: &WaveFormat,
    layout: PcmLayout,
    label: &str,
    sample_rate: u32,
    channels: u32,
) -> Result<WasapiStream, OpenFailure> {
    let h_event = audio_client
        .set_get_eventhandle()
        .map_err(|e| failed_at(device, "eventhandle", e))?;
    let buffer_size = audio_client
        .get_buffer_size()
        .map_err(|e| failed_at(device, "buffer_size", e))?;
    let render_client = audio_client
        .get_audiorenderclient()
        .map_err(|e| failed_at(device, "render_client", e))?;
    crate::vprintln!(
        "[WASAPI] Exclusive stream opened ({label}): {}Hz {}ch {}bit, buffer={}frames",
        sample_rate,
        channels,
        wave_fmt.get_validbitspersample(),
        buffer_size
    );
    Ok(WasapiStream::new(
        audio_client,
        render_client,
        h_event,
        layout,
        buffer_size,
        channels,
    ))
}

enum Realigned {
    Opened(AudioClient),
    /// This candidate stays refused: the error to log.
    Refused(WasapiError),
    Abort(OpenFailure),
}

/// Initialize again at the buffer size the driver reported when it refused the period. A
/// refused Initialize leaves the client unusable, hence the fresh one. The refused client's own
/// `get_buffer_size` is never judged for loss: it is the one call made on a client just refused.
fn initialize_realigned(
    device: &wasapi::Device,
    refused: AudioClient,
    first: WasapiError,
    wave_fmt: &WaveFormat,
    sample_rate: u32,
    label: &str,
) -> Realigned {
    let Ok(aligned) = refused.get_buffer_size() else {
        return Realigned::Refused(first);
    };
    drop(refused);
    let mut client = match device.get_iaudioclient() {
        Ok(c) => c,
        Err(e) => return Realigned::Abort(failed_at(device, "get_iaudioclient retry", e)),
    };
    let period_hns = calculate_period_100ns(i64::from(aligned), i64::from(sample_rate));
    let retried = timed_endpoint(format_args!("initialize (aligned, {label})"), || {
        client.initialize_client(
            wave_fmt,
            Direction::Render,
            StreamMode::EventsExclusive { period_hns },
            None,
        )
    });
    match retried {
        Ok(()) => Realigned::Opened(client),
        Err(e) => match judge_init(e) {
            InitVerdict::Abort(failure) => Realigned::Abort(failure),
            InitVerdict::Realign(e) | InitVerdict::Refused(e) => match refusal(device, e) {
                Ok(e) => Realigned::Refused(e),
                Err(failure) => Realigned::Abort(failure),
            },
        },
    }
}

fn open_exclusive_stream(
    device: &wasapi::Device,
    sample_rate: u32,
    channels: u32,
    source_bps: u32,
) -> Result<WasapiStream, OpenFailure> {
    let candidates = negotiate_format(sample_rate, channels, source_bps);
    let period_hns = exclusive_period(sample_rate);
    crate::vprintln!(
        "[WASAPI] Exclusive negotiate: {}Hz {}ch source {}bit, {} candidates",
        sample_rate,
        channels,
        source_bps,
        candidates.len()
    );

    for (idx, (wave_fmt, layout, label)) in candidates.iter().enumerate() {
        let untried = candidates.len() - idx - 1;
        // One line per attempt rather than the list up front: the timestamps show how long
        // each candidate held the driver, which a single list cannot.
        crate::vprintln!(
            "[WASAPI] Candidate {}/{}: {label}",
            idx + 1,
            candidates.len()
        );
        let mut audio_client = device
            .get_iaudioclient()
            .map_err(|e| failed_at(device, "get_iaudioclient", e))?;

        // Bound the borrow to this statement: the arms below use `audio_client` again.
        let initialized = timed_endpoint(format_args!("initialize ({label})"), || {
            audio_client.initialize_client(
                wave_fmt,
                Direction::Render,
                StreamMode::EventsExclusive { period_hns },
                None,
            )
        });
        let refused = match initialized {
            Ok(()) => {
                return finish_open(
                    device,
                    audio_client,
                    wave_fmt,
                    *layout,
                    label,
                    sample_rate,
                    channels,
                );
            }
            Err(e) => match judge_init(e) {
                InitVerdict::Abort(failure) => return Err(abort(failure, label, untried)),
                InitVerdict::Refused(e) => match refusal(device, e) {
                    Ok(e) => e,
                    Err(failure) => return Err(abort(failure, label, untried)),
                },
                InitVerdict::Realign(first) => {
                    match initialize_realigned(
                        device,
                        audio_client,
                        first,
                        wave_fmt,
                        sample_rate,
                        label,
                    ) {
                        Realigned::Opened(client) => {
                            return finish_open(
                                device,
                                client,
                                wave_fmt,
                                *layout,
                                &format!("aligned, {label}"),
                                sample_rate,
                                channels,
                            );
                        }
                        Realigned::Refused(e) => e,
                        Realigned::Abort(failure) => return Err(abort(failure, label, untried)),
                    }
                }
            },
        };
        // "Refused", not "format rejected": on an Active device ENDPOINT_CREATE_FAILED lands
        // here too, a device the driver could not configure rather than a format it lacks.
        crate::vprintln!("[WASAPI] Candidate refused ({label}): {refused}");
    }

    Err(OpenFailure::NoFormat)
}

/// Open a new exclusive stream. On failure returns the one event that says why; the render
/// thread exits with it. The caller has already dropped whatever client it held.
pub(super) fn try_open_stream(
    device: &wasapi::Device,
    start: &StreamStart,
) -> Result<WasapiStream, ExclusiveEvent> {
    open_exclusive_stream(
        device,
        start.sample_rate,
        start.channels,
        start.bits_per_sample,
    )
    .map_err(|failure| {
        crate::vprintln!("[WASAPI] Failed to open stream: {failure}");
        failure.into_event(start.stream_id)
    })
}

#[cfg(test)]
#[path = "../../../tests/unit/player/wasapi/endpoint.rs"]
mod tests;
