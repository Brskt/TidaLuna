//! Exclusive output on Linux: the card itself, borrowed from the sound server and opened by its
//! `hw:` name, where ALSA converts nothing.

mod lent;
mod reserve;
mod stream;

pub(super) use lent::{complete, unplugged, wait_for_return};
pub(super) use stream::AlsaStream;

use crate::player::exclusive::device::ExclusiveDevice;
use crate::player::exclusive::{EndpointFailure, ExclusiveEvent, StreamStart};
use crate::player::pulse::{self, HwPcm, Sink};
use crate::player::thread::output::is_default_selector;
use reserve::{Refusal, Reservation};
use std::time::{Duration, Instant};

/// How long an output may take to be listed when another program has just given its card back.
const LIST_WAIT: Duration = Duration::from_millis(500);
/// How long the server may take to close a card it has just lent.
const CLOSE_WAIT: Duration = Duration::from_secs(2);
const LOOK_AGAIN: Duration = Duration::from_millis(10);

pub(super) struct AlsaDevice {
    /// The server's name for the output.
    name: String,
    pcm: HwPcm,
    /// Held from the first stream to `release`, through every change of format.
    reservation: Option<Reservation>,
}

impl ExclusiveDevice for AlsaDevice {
    type Stream = AlsaStream;

    /// `device_id`: the server's name for the output, or a default selector.
    fn connect(device_id: &str) -> Result<Self, ExclusiveEvent> {
        let found = find(device_id)?;
        Ok(Self {
            name: found.sink.name,
            pcm: found.pcm,
            reservation: None,
        })
    }

    fn open(&mut self, start: &StreamStart) -> Result<AlsaStream, ExclusiveEvent> {
        if self.reservation.is_none() {
            // Looked up again: a card replugged since then can have another number.
            let found = find(&self.name)?;
            self.pcm = found.pcm;
            lent::borrowed(&found.sink, found.of_card);
            let taken = borrow(&found.sink, found.pcm.card);
            self.reservation = Some(taken.inspect_err(|_| lent::returned())?);
        }
        open_when_free(self.pcm, start)
    }

    fn release(&mut self) {
        if self.reservation.take().is_some() {
            lent::returned();
        }
    }
}

impl Drop for AlsaDevice {
    fn drop(&mut self) {
        self.release();
    }
}

struct Found {
    sink: Sink,
    pcm: HwPcm,
    /// Every output of its card, which leave the server's list together.
    of_card: Vec<Sink>,
}

fn find(device_id: &str) -> Result<Found, ExclusiveEvent> {
    wait_for_return(Some(device_id));
    let deadline = Instant::now() + LIST_WAIT;
    let (sink, sinks) = loop {
        let Some((sinks, default)) = pulse::sinks_and_default() else {
            return Err(ExclusiveEvent::InitFailed("no sound server answers".into()));
        };
        let wanted = match is_default_selector(device_id) {
            true => default.as_deref(),
            false => Some(device_id),
        };
        if let Some(sink) = sinks.iter().find(|s| Some(s.name.as_str()) == wanted) {
            break (sink.clone(), sinks);
        }
        if Instant::now() >= deadline {
            return Err(ExclusiveEvent::DeviceNotFound(format!(
                "output '{device_id}': not listed"
            )));
        }
        std::thread::sleep(LOOK_AGAIN);
    };
    let Some(pcm) = sink.pcm else {
        return Err(ExclusiveEvent::ModeDisabled(format!(
            "'{}' is no sound card",
            sink.name
        )));
    };
    if !pcm.first_output {
        return Err(ExclusiveEvent::ModeDisabled(format!(
            "'{}' is not the first output of its card",
            sink.name
        )));
    }
    let of_card = |other: &&Sink| other.pcm.is_some_and(|it| it.card == pcm.card);
    Ok(Found {
        sink,
        pcm,
        of_card: sinks.iter().filter(of_card).cloned().collect(),
    })
}

fn borrow(sink: &Sink, card: u32) -> Result<Reservation, ExclusiveEvent> {
    let reservation = Reservation::take(card, &sink.label).map_err(|refusal| match refusal {
        Refusal::Held(why) => ExclusiveEvent::DeviceLocked(format!("card {card}: {why}")),
        Refusal::OldSessionManager => ExclusiveEvent::ModeDisabled(
            "WirePlumber before 0.5.8 would rename the outputs of the card".into(),
        ),
        Refusal::Unavailable(why) => {
            ExclusiveEvent::ModeDisabled(format!("the card cannot be borrowed: {why}"))
        }
    })?;
    // PipeWire takes a lent card's outputs off its list a moment after its answer. Wait for that,
    // or old entries pass for listed again once the card is back. PulseAudio only suspends them.
    let left = match pulse::is_pipewire() {
        Some(true) => has_left(sink),
        other => other.map(|_| true),
    };
    match left {
        Some(true) => {}
        // The name can be free while PipeWire still uses the card, in a session of another user or
        // set not to lend: opened then, the card can lose its outputs.
        Some(false) if !reservation.was_held => {
            return Err(ExclusiveEvent::ModeDisabled(
                "the sound server does not lend its cards".into(),
            ));
        }
        Some(false) => crate::vprintln!("[ALSA]   card {card} lent, its outputs still listed"),
        None => return Err(ExclusiveEvent::InitFailed("no sound server answers".into())),
    }
    crate::vprintln!("[ALSA]   card {card} borrowed from the sound server");
    Ok(reservation)
}

/// Whether the output leaves the server's list in time; `None` when the server stops answering.
fn has_left(sink: &Sink) -> Option<bool> {
    let deadline = Instant::now() + CLOSE_WAIT;
    while pulse::sinks()?.iter().any(|s| s.name == sink.name) {
        if Instant::now() >= deadline {
            return Some(false);
        }
        std::thread::sleep(LOOK_AGAIN);
    }
    Some(true)
}

/// The server answers the request before it has closed the card, and a USB clock may need a second
/// try after a change of rate. A USB card pulled out answers `EIO` or `EPROTO` until it is gone.
fn open_when_free(pcm: HwPcm, start: &StreamStart) -> Result<AlsaStream, ExclusiveEvent> {
    let deadline = Instant::now() + CLOSE_WAIT;
    loop {
        let error = match AlsaStream::open(pcm, start) {
            Ok(stream) => return Ok(stream),
            Err(error) => error,
        };
        let passing = matches!(
            error.errno(),
            libc::EBUSY | libc::EPROTO | libc::ENXIO | libc::EIO
        );
        if !passing || Instant::now() >= deadline {
            let format_unsupported = ExclusiveEvent::FormatUnsupported {
                stream_id: start.stream_id,
            };
            return Err(match error {
                // Not `format_unsupported`: the next track would borrow this card for nothing.
                stream::OpenError::Never => {
                    ExclusiveEvent::InitFailed("the card takes no stereo PCM".into())
                }
                stream::OpenError::Format => format_unsupported,
                stream::OpenError::Setup(e) => {
                    crate::vprintln!("[ALSA]   {}Hz refused: {e}", start.sample_rate);
                    format_unsupported
                }
                stream::OpenError::Alsa(e) => match e.errno() {
                    libc::EBUSY => ExclusiveEvent::DeviceLocked(e.to_string()),
                    libc::ENODEV | libc::ENOENT | libc::ENXIO => {
                        EndpointFailure::GoneAtOpen(e.to_string()).into()
                    }
                    _ => ExclusiveEvent::InitFailed(e.to_string()),
                },
            });
        }
        std::thread::sleep(LOOK_AGAIN);
    }
}
