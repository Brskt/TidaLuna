pub(crate) mod app_lock;
pub(crate) mod autostart;
#[cfg(target_os = "macos")]
pub(crate) mod cef_app;
#[cfg(target_os = "macos")]
pub(crate) mod cef_loader;
pub(crate) mod clipboard;
#[cfg(target_os = "linux")]
pub(crate) mod desktop_entry;
pub(crate) mod durable_fs;
pub(crate) mod install_guard;
pub(crate) mod js_actions;
#[cfg(target_os = "linux")]
pub(crate) mod linux_launch;
pub(crate) mod media_controls;
pub(crate) mod opener;
#[cfg(target_os = "linux")]
pub(crate) mod peer_credentials;
pub(crate) mod process_args;
pub(crate) mod quit;
pub(crate) mod refusal;
pub(crate) mod sdk_storage;
pub(crate) mod secure_store;
// Linux only: on macOS `File::sync_all` issues `fcntl(F_FULLFSYNC)`, never the `fsync` it traces.
#[cfg(all(test, target_os = "linux"))]
#[path = "../../tests/unit/platform/syscall_trace.rs"]
pub(crate) mod syscall_trace;
#[cfg(target_os = "windows")]
pub(crate) mod thumbbar;
pub(crate) mod tray;
#[cfg(target_os = "macos")]
pub(crate) mod url_event;
#[cfg(target_os = "windows")]
pub(crate) mod url_scheme;
#[cfg(target_os = "windows")]
pub(crate) mod volume_sync;
#[cfg(target_os = "windows")]
pub(crate) mod windows_launch;
#[cfg(target_os = "linux")]
pub(crate) mod x11_class;

/// `s` as the NUL-terminated UTF-16 the wide Win32 calls take.
#[cfg(target_os = "windows")]
pub(crate) fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}
