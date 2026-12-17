//! Bun child process manager for native plugin modules.
//!
//! Plugins can include `.native.ts` files - CJS bundles targeting Node.js.
//! In upstream TidaLuna (Electron), these run in Node.js main process.
//! Here we spawn a Bun child process and communicate via JSON lines on stdin/stdout.
//!
//! Lifecycle:
//!   1. A plugin's `__Luna.registerNative` IPC -> spawn its Bun, one per `Reach` (`NATIVE_HOSTS`)
//!   2. Send `register` command with module code -> Bun evals, returns export names
//!   3. Plugin calls `__LunaNative.{name}` IPC -> `call` command to Bun -> result back
//!   4. App exit -> `NATIVE_HOSTS.close()` ends every process and starts none after

mod barrier;
mod ending;
mod host;
mod hosts;
mod live;
mod local_socket;
mod net_fetch;
mod pulse;
pub(crate) mod trust;

pub(crate) use barrier::Reach;
#[cfg(windows)]
pub(crate) use barrier::container::forget;
#[cfg(not(target_os = "linux"))]
pub(crate) use barrier::launcher;
pub(crate) use ending::{Gone, Retired};
pub(crate) use host::Host;
pub(crate) use hosts::Hosts;

use std::path::PathBuf;

/// Version the bundled Bun reports, or `None` when it is absent or refuses to answer.
/// Asked of the binary rather than baked from the build: a stale `dist/` is exactly the
/// case worth logging, and a constant would state the intent instead of the fact. Spawns;
/// callers gate on the log level, because `vprintln!` evaluates its arguments either way. Runs
/// after the update recovery, which may roll that binary back.
pub(crate) fn bundled_bun_version(_: &crate::updater::Recovered) -> Option<String> {
    let exe = std::env::current_exe().ok()?;
    let bun = find_binary(exe.parent()?, if cfg!(windows) { "bun.exe" } else { "bun" })?;
    let out = std::process::Command::new(bun)
        .arg("--version")
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let v = String::from_utf8_lossy(&out.stdout).trim().to_string();
    (!v.is_empty()).then_some(v)
}

/// The native root with its links resolved, spelled as Bun does. Windows and macOS keep a confined
/// process from resolving it; the host then compares with this one.
pub(crate) fn resolved_root(root: &std::path::Path) -> PathBuf {
    let real = std::fs::canonicalize(root).unwrap_or_else(|_| root.into());
    match real.to_str().and_then(|real| real.strip_prefix(r"\\?\")) {
        Some(plain) => plain.into(),
        None => real,
    }
}

/// Find a binary next to the executable, or fall back to bare name (resolved via PATH by OS).
pub(crate) fn find_binary(exe_dir: &std::path::Path, name: &str) -> Option<PathBuf> {
    // bin/ subdirectory (new layout)
    let bin = exe_dir.join("bin").join(name);
    if bin.exists() {
        return Some(bin);
    }
    // Flat layout (backward compat)
    let local = exe_dir.join(name);
    if local.exists() {
        return Some(local);
    }
    // No PATH fallback - fail closed for security
    None
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime.rs"]
mod tests;
