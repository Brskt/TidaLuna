use wasapi::WasapiError;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
};
use windows::core::HRESULT;

/// The HRESULT behind a wasapi error, for the variants that carry one. The only place that
/// reads a code: nothing downstream re-parses the Display text.
pub(super) fn hresult(e: &WasapiError) -> Option<HRESULT> {
    match e {
        WasapiError::Windows(w) | WasapiError::RegisterNotifications(w) => Some(w.code()),
        _ => None,
    }
}

/// The client died while a stream plays: every later call on it fails the same way and only a new
/// client recovers. The endpoint may still exist, reconfigured to a rate the open format misses.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(in crate::player) enum DeviceLoss {
    /// AUDCLNT_E_DEVICE_INVALIDATED: unplugged, disabled or reconfigured.
    Invalidated,
    /// AUDCLNT_E_RESOURCES_INVALIDATED: the exclusive stream was disconnected.
    ResourcesInvalidated,
    /// AUDCLNT_E_SERVICE_NOT_RUNNING: the Windows audio service stopped.
    ServiceStopped,
}

impl DeviceLoss {
    pub(super) fn of(e: &WasapiError) -> Option<Self> {
        match hresult(e)? {
            AUDCLNT_E_DEVICE_INVALIDATED => Some(Self::Invalidated),
            AUDCLNT_E_RESOURCES_INVALIDATED => Some(Self::ResourcesInvalidated),
            AUDCLNT_E_SERVICE_NOT_RUNNING => Some(Self::ServiceStopped),
            _ => None,
        }
    }
}

/// How a failed call on the open endpoint ends the stream. It travels inside the event the
/// render thread exits with; no exit can leave without saying why.
pub(in crate::player) enum EndpointFailure {
    /// The device went while the stream played.
    Lost(DeviceLoss),
    /// The device was gone when the stream was being opened: its text, for the log.
    GoneAtOpen(String),
    /// Any other error of the call that sizes the buffer: none is documented as transient.
    Broken(String),
}

impl EndpointFailure {
    pub(super) fn of(e: WasapiError) -> Self {
        match DeviceLoss::of(&e) {
            Some(loss) => Self::Lost(loss),
            None => Self::Broken(e.to_string()),
        }
    }
}
