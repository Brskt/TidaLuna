//! The value `TidaLunar` under the account's `Run` key.

use std::path::Path;

use windows_sys::Win32::Foundation::{ERROR_FILE_NOT_FOUND, ERROR_SUCCESS};
use windows_sys::Win32::System::Registry::{
    HKEY_CURRENT_USER, REG_SZ, RRF_RT_REG_BINARY, RRF_RT_REG_SZ, RegDeleteKeyValueW, RegGetValueW,
    RegSetKeyValueW,
};

use super::{gone, this_exe};
use crate::platform::wide;

const RUN: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
/// Task Manager's and Settings' switch. Read, never written: what the user switched off there stays
/// off.
const APPROVED: &str = r"Software\Microsoft\Windows\CurrentVersion\Explorer\StartupApproved\Run";
const NAME: &str = "TidaLunar";
/// The longest command line a `Run` value may hold.
const MAX_COMMAND: usize = 260;

/// The uninstaller compares against this exact shape; a test holds the two together.
fn run_command(exe: &Path) -> String {
    format!("\"{}\"", exe.display())
}

fn program_of(command: &str) -> Option<&Path> {
    command.strip_prefix('"')?.strip_suffix('"').map(Path::new)
}

/// The low bit of the first byte is the switch; no value means never switched off.
fn switched_off(approval: Option<&[u8]>) -> bool {
    approval.and_then(<[u8]>::first).is_some_and(|b| b & 1 != 0)
}

fn read(subkey: &str, flags: u32) -> Option<Vec<u8>> {
    let (subkey, name) = (wide(subkey), wide(NAME));
    // More than a `MAX_COMMAND` value takes; one that does not fit reads as no value.
    let mut data = vec![0u8; 4096];
    let mut len = data.len() as u32;
    // SAFETY: both names are NUL-terminated and `len` is the size of `data`.
    let status = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ptr(),
            flags,
            std::ptr::null_mut(),
            data.as_mut_ptr().cast(),
            &mut len,
        )
    };
    (status == ERROR_SUCCESS).then(|| {
        data.truncate(len as usize);
        data
    })
}

fn command() -> Option<String> {
    let data = read(RUN, RRF_RT_REG_SZ)?;
    let units: Vec<u16> = data
        .as_chunks::<2>()
        .0
        .iter()
        .map(|b| u16::from_le_bytes(*b))
        .take_while(|&u| u != 0)
        .collect();
    String::from_utf16(&units).ok()
}

fn write(exe: &Path) -> Result<(), String> {
    let command = run_command(exe);
    if command.encode_utf16().count() > MAX_COMMAND {
        return Err(format!("the app's path is over {MAX_COMMAND} characters"));
    }
    let (subkey, name, value) = (wide(RUN), wide(NAME), wide(&command));
    // SAFETY: the three strings are NUL-terminated and the length counts the value's NUL.
    let status = unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            subkey.as_ptr(),
            name.as_ptr(),
            REG_SZ,
            value.as_ptr().cast(),
            (value.len() * 2) as u32,
        )
    };
    match status {
        ERROR_SUCCESS => Ok(()),
        e => Err(format!("cannot write the Run entry (error {e})")),
    }
}

fn remove() -> Result<(), String> {
    let (subkey, name) = (wide(RUN), wide(NAME));
    // SAFETY: both names are NUL-terminated.
    let status = unsafe { RegDeleteKeyValueW(HKEY_CURRENT_USER, subkey.as_ptr(), name.as_ptr()) };
    match status {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND => Ok(()),
        e => Err(format!("cannot remove the Run entry (error {e})")),
    }
}

pub(crate) fn enabled() -> bool {
    command().is_some_and(|c| program_of(&c).is_some_and(|program| !gone(program)))
        && !switched_off(read(APPROVED, RRF_RT_REG_BINARY).as_deref())
}

pub(crate) fn set(on: bool) -> Result<(), String> {
    if on { write(&this_exe()?) } else { remove() }
}

#[cfg(test)]
#[path = "../../../tests/unit/platform/autostart/windows.rs"]
mod tests;
