//! Tells the player thread the output devices changed, for a fresh page list: on a device added,
//! removed or made active, as the official engine; a selected device's loss comes from its stream.
//! A Windows default change lists nothing: it retries a lost default's reopen and rebinds the sync.

#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "linux")]
mod server;
#[cfg(target_os = "windows")]
mod windows;

#[cfg(target_os = "linux")]
pub(crate) use linux::{Watches as DeviceWatch, start};
#[cfg(target_os = "macos")]
pub(crate) use macos::{Watch as DeviceWatch, start};
#[cfg(target_os = "windows")]
pub(crate) use windows::{Watch as DeviceWatch, start};

/// What the OS reported.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Change {
    /// An output came, went, or was made active.
    Devices,
    /// The output default moved, to a device or to none, in no fixed order with `Devices`.
    #[cfg(target_os = "windows")]
    DefaultOutput,
}

/// Runs on the OS's notification thread: it only queues a command, never blocks.
pub(crate) type Signal = std::sync::Arc<dyn Fn(Change) + Send + Sync>;
