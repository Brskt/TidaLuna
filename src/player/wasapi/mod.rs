//! The exclusive engine's device over WASAPI.

mod device;
mod endpoint;
mod fault;

pub(super) use device::WasapiDevice;
