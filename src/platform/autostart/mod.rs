//! Launch at login, off until asked for. The system's own entry is the only record of it: on when
//! the entry is there, not switched off by the system, and not known to name a missing program.

#[cfg_attr(target_os = "linux", path = "linux.rs")]
#[cfg_attr(target_os = "macos", path = "macos.rs")]
#[cfg_attr(target_os = "windows", path = "windows.rs")]
mod os;

pub(crate) use os::{enabled, set};

#[cfg(not(target_os = "macos"))]
fn this_exe() -> Result<std::path::PathBuf, String> {
    let exe =
        std::env::current_exe().map_err(|e| format!("cannot find the app's own path ({e})"))?;
    // A running exe can be replaced or renamed, and the system may still name its old path.
    if gone(&exe) {
        return Err("TidaLunar was moved or replaced, restart it".to_owned());
    }
    Ok(exe)
}

/// Only a path the system reports missing: one it cannot read may still exist.
#[cfg(not(target_os = "macos"))]
fn gone(path: &std::path::Path) -> bool {
    matches!(path.try_exists(), Ok(false))
}
