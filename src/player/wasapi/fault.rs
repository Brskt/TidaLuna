use wasapi::WasapiError;
use windows::Win32::Media::Audio::{
    AUDCLNT_E_DEVICE_INVALIDATED, AUDCLNT_E_RESOURCES_INVALIDATED, AUDCLNT_E_SERVICE_NOT_RUNNING,
};
use windows::core::HRESULT;

use crate::player::exclusive::EndpointFailure;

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
pub(super) enum DeviceLoss {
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

impl From<DeviceLoss> for EndpointFailure {
    fn from(loss: DeviceLoss) -> Self {
        Self::Lost(format!("{loss:?}"))
    }
}

impl From<WasapiError> for EndpointFailure {
    fn from(e: WasapiError) -> Self {
        match DeviceLoss::of(&e) {
            Some(loss) => loss.into(),
            None => Self::Broken(e.to_string()),
        }
    }
}
