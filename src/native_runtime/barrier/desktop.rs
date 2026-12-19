//! Windows desktops: what a process sees of the screen, the windows and the clipboard. A plugin's
//! Bun gets a desktop of its own, on a window station the user never sees.

use std::ffi::OsStr;
use std::io;
use std::os::windows::ffi::OsStrExt;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};

use windows_sys::Win32::Foundation::{ERROR_ACCESS_DENIED, GENERIC_READ, GetLastError};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES, TOKEN_QUERY, TOKEN_USER,
    TokenUser,
};
use windows_sys::Win32::Storage::FileSystem::READ_CONTROL;
use windows_sys::Win32::System::StationsAndDesktops::{
    CloseDesktop, CloseWindowStation, CreateDesktopW, CreateWindowStationW, DESKTOP_CREATEWINDOW,
    DESKTOP_READOBJECTS, DESKTOP_WRITEOBJECTS, GetProcessWindowStation, GetUserObjectInformationW,
    HDESK, HWINSTA, SetProcessWindowStation, UOI_NAME,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};
use windows_sys::Win32::UI::WindowsAndMessaging::{WINSTA_CREATEDESKTOP, WINSTA_READATTRIBUTES};

use super::container::{Local, wide};

/// A desktop for one process, on the station Windows names after this logon session: naming one
/// takes an administrator. On the user's desktop a container copies the screen and lists every
/// window, which no job limit stops.
pub(super) struct Desktop {
    station: HWINSTA,
    desktop: HDESK,
    /// `station\desktop` and a NUL, as `STARTUPINFOW::lpDesktop` takes it.
    path: Vec<u16>,
}

impl Desktop {
    /// The desktop `name`, open to the system, this user and `container` alone. A station that
    /// was there already keeps its own rights; the desktop's are these.
    pub(super) fn for_container(name: &OsStr, container: PSID) -> io::Result<Self> {
        let rights = Rights::for_container(container)?;
        // SAFETY: no argument.
        unsafe { windows_sys::Win32::Foundation::SetLastError(0) };
        let station = create_station(&rights)?;
        // SAFETY: no argument.
        let existed = unsafe { GetLastError() };
        diag_station(station, existed);
        let mut made = Self {
            station,
            desktop: null_mut(),
            path: Vec::new(),
        };
        made.desktop = create_desktop(station, &wide(name)?, &rights)?;
        made.path = station_name(station)?;
        made.path.push(u16::from(b'\\'));
        made.path.extend(name.encode_wide());
        made.path.push(0);
        Ok(made)
    }

    pub(super) fn path(&mut self) -> *mut u16 {
        self.path.as_mut_ptr()
    }
}

impl Drop for Desktop {
    fn drop(&mut self) {
        // SAFETY: both handles were made here and are closed once; a null desktop was never made.
        unsafe {
            if !self.desktop.is_null() {
                CloseDesktop(self.desktop);
            }
            CloseWindowStation(self.station);
        }
    }
}

/// DIAG branch only: whether the station was there already, and the rights it has.
fn diag_station(station: HWINSTA, last_error: u32) {
    use windows_sys::Win32::Security::Authorization::{
        ConvertSecurityDescriptorToStringSecurityDescriptorW, GetSecurityInfo, SE_WINDOW_OBJECT,
    };
    use windows_sys::Win32::Security::DACL_SECURITY_INFORMATION;
    let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
    // SAFETY: a station this process holds; the call fills `descriptor` for `LocalFree`.
    let read = unsafe {
        GetSecurityInfo(
            station,
            SE_WINDOW_OBJECT,
            DACL_SECURITY_INFORMATION,
            null_mut(),
            null_mut(),
            null_mut(),
            null_mut(),
            &raw mut descriptor,
        )
    };
    if read != 0 {
        eprintln!("diag station: last error {last_error}, its rights unread: {read}");
        return;
    }
    let _descriptor = Local(descriptor);
    let mut text: *mut u16 = null_mut();
    // SAFETY: the descriptor is live; the call fills `text` for `LocalFree`.
    let converted = unsafe {
        ConvertSecurityDescriptorToStringSecurityDescriptorW(
            descriptor,
            SDDL_REVISION_1,
            DACL_SECURITY_INFORMATION,
            &raw mut text,
            null_mut(),
        )
    };
    if converted == 0 {
        eprintln!("diag station: last error {last_error}, rights unconverted");
        return;
    }
    let _text = Local(text.cast());
    let mut len = 0;
    // SAFETY: the string ends with a NUL.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` units, read before the string is freed.
    let sddl = String::from_utf16_lossy(unsafe { std::slice::from_raw_parts(text, len) });
    eprintln!(
        "diag station {}: last error {last_error}, rights {sddl}",
        String::from_utf16_lossy(&station_name(station).unwrap_or_default())
    );
}

/// A security descriptor for `LocalFree`.
struct Rights(Local);

impl Rights {
    fn for_container(container: PSID) -> io::Result<Self> {
        let sddl = format!(
            "D:(A;;GA;;;SY)(A;;GA;;;{})(A;;GA;;;{})",
            this_user()?,
            sid_string(container)?
        );
        let sddl = wide(sddl.as_ref())?;
        let mut descriptor: PSECURITY_DESCRIPTOR = null_mut();
        // SAFETY: the string ends with a NUL; the call fills `descriptor` for `LocalFree`.
        let converted = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut descriptor,
                null_mut(),
            )
        };
        if converted == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(Self(Local(descriptor)))
    }

    fn attributes(&self) -> SECURITY_ATTRIBUTES {
        SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: self.0.0,
            bInheritHandle: 0,
        }
    }
}

/// Asks for less when refused, as Chromium does for a creator with a restricted token.
fn create_station(rights: &Rights) -> io::Result<HWINSTA> {
    let attributes = rights.attributes();
    for access in [
        GENERIC_READ | WINSTA_CREATEDESKTOP as u32,
        (WINSTA_READATTRIBUTES | WINSTA_CREATEDESKTOP) as u32,
    ] {
        // SAFETY: a null name asks for this session's station; the attributes live past the call.
        let station = unsafe { CreateWindowStationW(null(), 0, access, &raw const attributes) };
        if !station.is_null() {
            return Ok(station);
        }
        // SAFETY: no argument.
        if unsafe { GetLastError() } != ERROR_ACCESS_DENIED {
            break;
        }
    }
    Err(io::Error::last_os_error())
}

/// A desktop is made on the station of the caller: this process moves to `station` for the call.
fn create_desktop(station: HWINSTA, name: &[u16], rights: &Rights) -> io::Result<HDESK> {
    let attributes = rights.attributes();
    // SAFETY: no argument.
    let own = unsafe { GetProcessWindowStation() };
    // SAFETY: a station this process holds.
    if unsafe { SetProcessWindowStation(station) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the name ends with a NUL; the attributes live past the call.
    let desktop = unsafe {
        CreateDesktopW(
            name.as_ptr(),
            null(),
            null(),
            0,
            DESKTOP_CREATEWINDOW | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS | READ_CONTROL,
            &raw const attributes,
        )
    };
    let made = if desktop.is_null() {
        Err(io::Error::last_os_error())
    } else {
        Ok(desktop)
    };
    // SAFETY: the station this process was on, which it still holds.
    if unsafe { SetProcessWindowStation(own) } == 0 {
        let back = io::Error::last_os_error();
        if let Ok(desktop) = made {
            // SAFETY: made above, closed once.
            unsafe { CloseDesktop(desktop) };
        }
        return Err(back);
    }
    made
}

fn station_name(station: HWINSTA) -> io::Result<Vec<u16>> {
    let mut name = [0u16; 256];
    let mut needed = 0;
    // SAFETY: the buffer has the size it says.
    let named = unsafe {
        GetUserObjectInformationW(
            station,
            UOI_NAME,
            name.as_mut_ptr().cast(),
            size_of_val(&name) as u32,
            &raw mut needed,
        )
    };
    if named == 0 {
        return Err(io::Error::last_os_error());
    }
    let len = name
        .iter()
        .position(|&unit| unit == 0)
        .unwrap_or(name.len());
    Ok(name[..len].to_vec())
}

fn this_user() -> io::Result<String> {
    let mut token = null_mut();
    // SAFETY: the pseudo handle of this process, and a place for the token's.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &raw mut token) } == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call handed the handle over.
    let token = unsafe { OwnedHandle::from_raw_handle(token) };
    // A TOKEN_USER and the largest SID fit, aligned for the struct.
    let mut buffer = [0u64; 64];
    let mut size = 0;
    // SAFETY: the buffer has the size it says.
    let asked = unsafe {
        GetTokenInformation(
            token.as_raw_handle(),
            TokenUser,
            buffer.as_mut_ptr().cast(),
            size_of_val(&buffer) as u32,
            &raw mut size,
        )
    };
    if asked == 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the call wrote a TOKEN_USER at the start of the buffer, its SID after it.
    sid_string(unsafe { (*buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid })
}

fn sid_string(sid: PSID) -> io::Result<String> {
    let mut text: *mut u16 = null_mut();
    // SAFETY: the call fills `text` with a string for `LocalFree` when it succeeds.
    if unsafe { ConvertSidToStringSidW(sid, &raw mut text) } == 0 {
        return Err(io::Error::last_os_error());
    }
    let _free = Local(text.cast());
    let mut len = 0;
    // SAFETY: the string ends with a NUL.
    while unsafe { *text.add(len) } != 0 {
        len += 1;
    }
    // SAFETY: `len` units, read before the string is freed.
    Ok(String::from_utf16_lossy(unsafe {
        std::slice::from_raw_parts(text, len)
    }))
}
