//! Both ends of the link pipe, and the message sent through it.

use std::ptr;

use windows_sys::Win32::Foundation::{
    CloseHandle, GENERIC_WRITE, GetLastError, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_SHARE_NONE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile, SECURITY_ANONYMOUS,
    SECURITY_SQOS_PRESENT, WriteFile,
};
use windows_sys::Win32::System::Pipes::{
    CreateNamedPipeW, DisconnectNamedPipe, PIPE_READMODE_MESSAGE, PIPE_TYPE_MESSAGE,
    PIPE_UNLIMITED_INSTANCES, PIPE_WAIT,
};

use crate::platform::app_lock::{self, HandOff};

/// Bounds one message. A longer write is refused rather than reassembled. The
/// pipe is in message mode.
pub(super) const MAX_LINK: usize = app_lock::MAX_LINK;

/// One server end of the link pipe, or `None` once the name is unusable.
pub(super) fn create_instance(pipe_name: &[u16]) -> Option<HANDLE> {
    // SAFETY: pipe_name is NUL-terminated UTF-16; returns an owned handle or
    // INVALID_HANDLE_VALUE.
    let pipe = unsafe {
        CreateNamedPipeW(
            pipe_name.as_ptr(),
            PIPE_ACCESS_INBOUND,
            PIPE_TYPE_MESSAGE | PIPE_READMODE_MESSAGE | PIPE_WAIT,
            PIPE_UNLIMITED_INSTANCES,
            0,
            MAX_LINK as u32,
            0,
            ptr::null(),
        )
    };
    if pipe == INVALID_HANDLE_VALUE {
        // SAFETY: reads this thread's last error, set by the call above.
        crate::vprintln!("[LOCK]   Link pipe unavailable: {}", unsafe {
            GetLastError()
        });
        return None;
    }
    Some(pipe)
}

/// The client end of the link pipe, or `None` when no free instance answers.
///
/// Anonymous: whoever serves the name gets no token of ours to impersonate, even
/// before `connect_link_pipe` has checked who that is.
pub(super) fn open_instance(pipe_name: &[u16]) -> Option<HANDLE> {
    // SAFETY: pipe_name is NUL-terminated UTF-16; returns an owned handle or
    // INVALID_HANDLE_VALUE when no free server end exists.
    let pipe = unsafe {
        CreateFileW(
            pipe_name.as_ptr(),
            GENERIC_WRITE,
            FILE_SHARE_NONE,
            ptr::null(),
            OPEN_EXISTING,
            SECURITY_SQOS_PRESENT | SECURITY_ANONYMOUS,
            ptr::null_mut(),
        )
    };
    (pipe != INVALID_HANDLE_VALUE).then_some(pipe)
}

/// Reads one message off a connected instance, then closes it.
pub(super) fn serve_instance(pipe: HANDLE) {
    let mut buf = [0u8; MAX_LINK];
    let mut read: u32 = 0;
    // SAFETY: buf outlives the call and read receives the count.
    let ok = unsafe {
        ReadFile(
            pipe,
            buf.as_mut_ptr(),
            MAX_LINK as u32,
            &mut read,
            ptr::null_mut(),
        )
    };
    if ok != 0
        && let Ok(url) = std::str::from_utf8(&buf[..read as usize])
    {
        crate::ui::deep_link::deliver(url);
    }

    // SAFETY: our own server end; disconnect then close, once.
    unsafe {
        DisconnectNamedPipe(pipe);
        CloseHandle(pipe);
    }
}

/// Writes one whole message into a connected client end, then closes it.
pub(super) fn write_link(pipe: HANDLE, url: &str) -> HandOff {
    let mut written: u32 = 0;
    // SAFETY: url outlives the call; written receives the count.
    let ok = unsafe {
        WriteFile(
            pipe,
            url.as_ptr(),
            url.len() as u32,
            &mut written,
            ptr::null_mut(),
        )
    };
    // SAFETY: our own client end, closed once.
    unsafe { CloseHandle(pipe) };
    if ok != 0 && written as usize == url.len() {
        HandOff::Landed
    } else {
        HandOff::Failed
    }
}
