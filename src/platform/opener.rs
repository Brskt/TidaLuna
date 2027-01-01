//! Opening a link or a folder with the OS.

/// Parses `target` as an http or https link, or returns `None`. Callers hand the OS the parsed
/// text, not the original: the parser drops a tab or newline and escapes a NUL, which `xdg-open`
/// or the shell would otherwise receive as written.
pub(crate) fn web_url(target: &str) -> Option<url::Url> {
    url::Url::parse(target)
        .ok()
        .filter(|u| matches!(u.scheme(), "http" | "https"))
}

/// What a plugin may have the OS open: an https URL, parsed as `web_url` does. Local files,
/// executables and other protocol handlers are refused.
pub(crate) fn safe_open_url(target: &str) -> Option<url::Url> {
    web_url(target).filter(|u| u.scheme() == "https")
}

/// Why an open request did not start. It never carries the target: a URL can hold a token.
#[derive(Debug)]
pub(crate) enum OpenError {
    /// The system opener could not be started.
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    Spawn(std::io::Error),
    /// The shell refused the target, with its last error code.
    #[cfg(target_os = "windows")]
    Shell(u32),
    /// COM could not be initialized on the shell thread.
    #[cfg(target_os = "windows")]
    Com(i32),
    /// Nothing answered: no runtime, or the shell thread did not start or panicked.
    NotStarted,
}

impl std::fmt::Display for OpenError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(any(target_os = "linux", target_os = "macos"))]
            Self::Spawn(e) => write!(f, "could not start the system opener: {e}"),
            #[cfg(target_os = "windows")]
            Self::Shell(code) => write!(f, "the shell refused it (error {code})"),
            #[cfg(target_os = "windows")]
            Self::Com(hr) => write!(f, "COM initialization failed ({hr:#x})"),
            Self::NotStarted => f.write_str("the launch never started"),
        }
    }
}

type OpenAnswer = Box<dyn FnOnce(Result<(), OpenError>) + Send>;

/// The answer an open request owes its caller, given when the launch ends, not when the opened
/// application exits (which may take hours). If dropped unanswered (no runtime, or the shell
/// thread failed to start or panicked), it answers `NotStarted`, leaving no promise waiting.
pub(crate) struct Settle(Option<OpenAnswer>);

impl Settle {
    pub(crate) fn new(answer: impl FnOnce(Result<(), OpenError>) + Send + 'static) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn give(mut self, outcome: Result<(), OpenError>) {
        if let Some(answer) = self.0.take() {
            answer(outcome);
        }
    }
}

impl Drop for Settle {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(Err(OpenError::NotStarted));
        }
    }
}

/// Who asked for a launch outside the app: the user through the app's own controls, or a page,
/// which spends the ticket of a real input.
pub(crate) enum Opener {
    User,
    Page(crate::ui::activation::Ticket),
}

pub(crate) fn open_in_os(target: impl AsRef<std::ffi::OsStr>, by: Opener) {
    open_in_os_then(target, by, Settle::new(|_| {}));
}

/// Opens `target` with the OS and calls `settle` once the launch is over: on the caller's thread
/// under Unix, on the `shell-open` thread under Windows. Failures are logged here, not by callers.
pub(crate) fn open_in_os_then(target: impl AsRef<std::ffi::OsStr>, by: Opener, settle: Settle) {
    let by = match by {
        Opener::User => "the user",
        Opener::Page(_) => "a page, on the user's input",
    };
    crate::vprintln!("[SHELL]  Opening for {by}");
    let target = target.as_ref();
    #[cfg(target_os = "windows")]
    {
        // ShellExecuteExW, not `cmd /C start`: the latter treats `&` in a URL query
        // string as a command separator, truncating links like `?a=1&token=2`.
        use std::os::windows::ffi::OsStrExt;
        let file: Vec<u16> = target.encode_wide().chain(std::iter::once(0)).collect();
        // Own thread, unlike the Unix spawn below, which returns once a child is launched.
        // Resolving a file association can reach a COM shell extension with no time bound, and
        // callers are mostly UI-thread menu items and link clicks, which must keep repainting.
        let spawned = std::thread::Builder::new()
            .name("shell-open".into())
            .spawn(move || settle.give(shell_execute(&file)));
        // A thread that failed to start drops its closure, and `settle` with it: the drop answers
        // `NotStarted`.
        if let Err(e) = spawned {
            crate::verr!("[SHELL]  Could not spawn the shell-open thread: {e}");
        }
    }
    #[cfg(any(target_os = "linux", target_os = "macos"))]
    {
        #[cfg(target_os = "linux")]
        const OPENER: &str = "xdg-open";
        #[cfg(target_os = "macos")]
        const OPENER: &str = "open";
        let Some(rt) = crate::state::RT_HANDLE.get() else {
            crate::verr!("[SHELL]  No runtime to run {OPENER}, target not opened");
            return;
        };
        match launch_detached(rt, OPENER, target) {
            Ok(()) => settle.give(Ok(())),
            Err(e) => {
                crate::verr!("[SHELL]  Could not run {OPENER}: {e}");
                settle.give(Err(OpenError::Spawn(e)));
            }
        }
    }
}

/// Starts `opener` on `target` and returns once it runs, not when it exits: `xdg-open` can live
/// as long as the browser it started. A spawned task waits on the child to reap it; a dropped
/// child would stay a zombie until the runtime's driver happens to wake.
#[cfg(any(target_os = "linux", target_os = "macos"))]
fn launch_detached(
    rt: &tokio::runtime::Handle,
    opener: &str,
    target: &std::ffi::OsStr,
) -> std::io::Result<()> {
    // Enter the runtime: the spawn registers the child with its drivers, and callers reach here
    // from the CEF UI thread, which has no runtime context.
    let mut child = {
        let _guard = rt.enter();
        tokio::process::Command::new(opener).arg(target).spawn()?
    };
    rt.spawn(async move {
        let _ = child.wait().await;
    });
    Ok(())
}

/// The shell's verdict on `file`, a null-terminated UTF-16 path or URL.
#[cfg(target_os = "windows")]
fn shell_execute(file: &[u16]) -> Result<(), OpenError> {
    use windows_sys::Win32::Foundation::GetLastError;
    use windows_sys::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx};
    use windows_sys::Win32::UI::Shell::{
        SEE_MASK_FLAG_NO_UI, SEE_MASK_NOASYNC, SHELLEXECUTEINFOW, ShellExecuteExW,
    };
    use windows_sys::Win32::UI::WindowsAndMessaging::SW_SHOWNORMAL;
    // A shell extension may be COM-based; this thread has to be initialized before the call.
    // STA, as the ASIO path does; S_FALSE says the thread already was, which is equally usable.
    // SAFETY: the reserved first argument must be null, and it is.
    let hr = unsafe { CoInitializeEx(std::ptr::null(), COINIT_APARTMENTTHREADED as u32) };
    if hr < 0 {
        crate::verr!("[SHELL]  CoInitializeEx failed ({hr:#x}), target not opened");
        return Err(OpenError::Com(hr));
    }
    let verb: Vec<u16> = "open\0".encode_utf16().collect();
    let mut info = SHELLEXECUTEINFOW {
        cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
        // NO_UI: a failure is the caller's answer, not a system dialog over the app. NOASYNC:
        // this thread ends right after; the shell has to finish before returning.
        fMask: SEE_MASK_NOASYNC | SEE_MASK_FLAG_NO_UI,
        lpVerb: verb.as_ptr(),
        lpFile: file.as_ptr(),
        nShow: SW_SHOWNORMAL,
        ..Default::default()
    };
    // SAFETY: `info` is sized and zeroed but for the fields set above; verb and file are
    // null-terminated UTF-16 that outlive the call, and the null pointers mean "no parameters,
    // default directory".
    if unsafe { ShellExecuteExW(&mut info) } != 0 {
        return Ok(());
    }
    // SAFETY: no precondition; it reads this thread's error, set by the failed call above.
    let code = unsafe { GetLastError() };
    crate::verr!("[SHELL]  The shell did not open the target (error {code})");
    Err(OpenError::Shell(code))
}

#[cfg(test)]
#[path = "../../tests/unit/platform/opener.rs"]
mod tests;
