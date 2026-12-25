use std::io::{self, Write};
use std::path::Path;
use std::process::Command;
use std::thread;
use std::time::Duration;

use anyhow::{Context, Result, bail};

use crate::platform::EXE_NAME;

#[cfg(target_os = "windows")]
pub(crate) fn wait_for_pid(pid: u32) -> Result<()> {
    use windows_sys::Win32::Foundation::CloseHandle;
    use windows_sys::Win32::System::Threading::{
        OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
    };

    const WAIT_OBJECT_0: u32 = 0x00000000;
    const WAIT_TIMEOUT: u32 = 0x00000102;

    // SAFETY: no pointer argument; returns an owned handle or null.
    let handle = unsafe { OpenProcess(PROCESS_SYNCHRONIZE, 0, pid) };
    if handle.is_null() {
        // Process already gone
        return Ok(());
    }
    // SAFETY: `handle` is the live handle opened above, with SYNCHRONIZE.
    let result = unsafe { WaitForSingleObject(handle, 30_000) };
    // SAFETY: `handle` is ours and closed once, before any return.
    unsafe { CloseHandle(handle) };
    match result {
        WAIT_OBJECT_0 => Ok(()),
        WAIT_TIMEOUT => bail!("timeout waiting for PID {pid} to exit"),
        _ => bail!("WaitForSingleObject failed for PID {pid} (code {result:#010x})"),
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn wait_for_pid(pid: u32) -> Result<()> {
    use std::ffi::c_int;
    // SAFETY: `kill(2)` from the C library, `pid_t` being `int` on every supported Unix.
    unsafe extern "C" {
        fn kill(pid: c_int, sig: c_int) -> c_int;
    }

    for _ in 0..60 {
        // SAFETY: signal 0 sends nothing, it only asks whether the process exists.
        if unsafe { kill(pid as c_int, 0) } != 0 {
            return Ok(());
        }
        thread::sleep(Duration::from_millis(500));
    }
    bail!("timeout waiting for PID {pid} to exit");
}

/// What opening a file for writing says about whether the update can replace it.
enum Access {
    Free,
    /// A running program has it: the one sign worth waiting out.
    InUse,
    /// Writing is refused (read-only attribute or mode, folder rights). That says nothing about a
    /// lock, and the apply renames instead of writing: the rename decides.
    Refused,
}

pub(crate) fn probe_exclusive_access(app_dir: &Path) -> Result<()> {
    // Check the exe at root
    let mut paths_to_check: Vec<std::path::PathBuf> = vec![app_dir.join(EXE_NAME)];

    // Check CEF DLLs in both old (root) and new (bin/cef/) layouts
    let cef_libs: &[&str] = if cfg!(target_os = "windows") {
        &[
            "libcef.dll",
            "chrome_elf.dll",
            "libEGL.dll",
            "libGLESv2.dll",
        ]
    } else {
        &["libcef.so"]
    };
    for lib in cef_libs {
        for subdir in &["", "cef", "bin/cef"] {
            paths_to_check.push(app_dir.join(subdir).join(lib));
        }
    }

    // Check bun in both old (root) and new (bin/) layouts
    let bun_name = if cfg!(target_os = "windows") {
        "bun.exe"
    } else {
        "bun"
    };
    paths_to_check.push(app_dir.join(bun_name));
    paths_to_check.push(app_dir.join("bin").join(bun_name));

    for path in &paths_to_check {
        let present = path
            .try_exists()
            .with_context(|| format!("cannot check {}", path.display()))?;
        if !present {
            continue;
        }
        let display = path.file_name().unwrap_or_default().to_string_lossy();

        let mut locked = true;
        for attempt in 1..=3 {
            let access = try_exclusive_access(path)
                .with_context(|| format!("cannot open {} for writing", path.display()))?;
            match access {
                Access::Free => {}
                Access::Refused => {
                    say!("[updater] {display} is not writable; the apply renames it")
                }
                Access::InUse => {
                    say!("[updater] {display} is locked, retry {attempt}/3...");
                    thread::sleep(Duration::from_secs(2));
                    continue;
                }
            }
            locked = false;
            break;
        }

        if locked {
            bail!("{display} is still locked by another process; cannot update");
        }
    }
    Ok(())
}

#[cfg(target_os = "windows")]
fn try_exclusive_access(path: &Path) -> io::Result<Access> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Foundation::{
        CloseHandle, ERROR_ACCESS_DENIED, ERROR_SHARING_VIOLATION, GENERIC_WRITE,
        INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, OPEN_EXISTING,
    };

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    // SAFETY: `wide` is NUL-terminated and outlives the call; null security attributes and
    // template are the documented defaults. Returns an owned handle or INVALID_HANDLE_VALUE.
    let handle = unsafe {
        CreateFileW(
            wide.as_ptr(),
            GENERIC_WRITE,
            0, // no sharing
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_ATTRIBUTE_NORMAL,
            std::ptr::null_mut(),
        )
    };

    if handle == INVALID_HANDLE_VALUE {
        // Read right after the failed call, nothing in between.
        let error = io::Error::last_os_error();
        // A running exe or a loaded DLL answers 32; 5 is a refusal (read-only, ACL).
        return match error.raw_os_error() {
            Some(code) if code == ERROR_SHARING_VIOLATION as i32 => Ok(Access::InUse),
            Some(code) if code == ERROR_ACCESS_DENIED as i32 => Ok(Access::Refused),
            _ => Err(error),
        };
    }
    // SAFETY: `handle` is the valid handle opened above, closed once.
    unsafe { CloseHandle(handle) };
    Ok(Access::Free)
}

#[cfg(not(target_os = "windows"))]
fn try_exclusive_access(path: &Path) -> io::Result<Access> {
    // Only a running executable refuses writing (ETXTBSY); a mapped library does not.
    match std::fs::OpenOptions::new().write(true).open(path) {
        Ok(_) => Ok(Access::Free),
        Err(e) if e.kind() == io::ErrorKind::ExecutableFileBusy => Ok(Access::InUse),
        Err(e)
            if matches!(
                e.kind(),
                io::ErrorKind::PermissionDenied | io::ErrorKind::ReadOnlyFilesystem
            ) =>
        {
            Ok(Access::Refused)
        }
        Err(e) => Err(e),
    }
}

pub(crate) fn relaunch(app_dir: &Path) -> Result<()> {
    let exe = app_dir.join(EXE_NAME);

    let mut cmd = Command::new(&exe);
    cmd.current_dir(app_dir);

    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x08000000); // CREATE_NO_WINDOW - app will create its own
    }

    cmd.spawn()
        .with_context(|| format!("failed to relaunch {}", exe.display()))?;

    Ok(())
}

#[cfg(target_os = "windows")]
pub(crate) fn show_error(msg: &str) {
    use std::ffi::OsStr;
    use std::os::windows::ffi::OsStrExt;

    let wide_msg: Vec<u16> = OsStr::new(msg).encode_wide().chain(Some(0)).collect();
    let wide_title: Vec<u16> = OsStr::new("TidaLunar Update Error")
        .encode_wide()
        .chain(Some(0))
        .collect();

    // SAFETY: both strings are NUL-terminated and outlive the blocking call; no owner window.
    unsafe {
        windows_sys::Win32::UI::WindowsAndMessaging::MessageBoxW(
            std::ptr::null_mut(),
            wide_msg.as_ptr(),
            wide_title.as_ptr(),
            windows_sys::Win32::UI::WindowsAndMessaging::MB_OK
                | windows_sys::Win32::UI::WindowsAndMessaging::MB_ICONERROR,
        );
    }
}

#[cfg(not(target_os = "windows"))]
pub(crate) fn show_error(msg: &str) {
    say!("ERROR: {msg}");
    // A menu launch shows no stderr. Not awaited, or a slow notification server would hold the
    // relaunch.
    let _ = Command::new("notify-send")
        .args(["--urgency=critical", "--icon=tidalunar", "TidaLunar", msg])
        .spawn();
}

#[cfg(test)]
#[path = "../tests/unit/process/process_tests.rs"]
mod process_tests;
