//! What a Linux launch settles before CEF starts: an X11 display, and a usable sandbox helper.

use super::refusal::refuse_to_start;

/// Populate DISPLAY when launched from a shell without a graphical session env;
/// the X11 ozone backend needs it to reach the X server (XWayland under a
/// Wayland session, or a native X server).
pub(crate) fn ensure_x11_env() {
    if std::env::var_os("DISPLAY").is_none() {
        // SAFETY: one thread runs here: `main` has started none, and `/proc/self/task` shows that
        // the linked libraries' constructors leave none.
        unsafe {
            std::env::set_var("DISPLAY", ":0");
        }
    }
}

/// Refuses the launch on a `chrome-sandbox` that is present but usable as neither sandbox.
pub(crate) fn check_chrome_sandbox(exe_dir: Option<&std::path::Path>) {
    use std::os::unix::fs::MetadataExt;
    use std::path::PathBuf;

    // Resolution order:
    //   1. CHROME_DEVEL_SANDBOX env (set by /usr/bin/tidalunar.real launcher
    //      under packaged install, points at /opt/tidalunar/bin/cef/chrome-sandbox).
    //   2. exe_dir-relative bin/cef/chrome-sandbox (covers unpackaged dev runs
    //      and the .tar.gz, which ships the helper without the setuid bit).
    let sandbox_path: Option<PathBuf> = std::env::var_os("CHROME_DEVEL_SANDBOX")
        .map(PathBuf::from)
        .or_else(|| exe_dir.map(|d| d.join("bin").join("cef").join("chrome-sandbox")));

    if let Some(path) = sandbox_path {
        match std::fs::metadata(&path) {
            Ok(meta) => {
                let mode = meta.mode();
                let is_setuid_root = meta.uid() == 0 && (mode & 0o4000) != 0;
                let is_executable = (mode & 0o111) != 0;
                // Both are valid:
                //   - setuid root -> legacy SUID sandbox (postinst chmod 4755
                //     when unprivileged userns is unavailable)
                //   - normal executable, not setuid -> namespace sandbox
                //     (Chromium picks userns automatically when chrome-sandbox
                //     is present but not setuid root)
                // Fail fast when the file is there and is neither: an administrative
                // misconfiguration, loud rather than a silent fallback to no sandbox.
                // Fatal: must be loud at LOGS=0, and still traced on a desktop
                // launch where nothing is attached to stderr.
                if !is_setuid_root && !is_executable {
                    refuse_to_start(&format!(
                        "chrome-sandbox at {} is neither setuid-root nor a normal \
                        executable. Reinstall the .deb or fix the binary's permissions.",
                        path.display()
                    ));
                }
            }
            Err(_) => {
                // Any failure to read it, absence most often, is left to Chromium: it falls back
                // to the namespace sandbox when userns is available, or says why it cannot
                // (Ubuntu 24.04+ apparmor, no .deb profile).
            }
        }
    }
}
