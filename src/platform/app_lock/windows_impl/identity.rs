//! The accounts behind our token and behind a kernel object, as SID strings.

use std::ffi::OsString;
use std::os::windows::ffi::OsStringExt;
use std::ptr;

use windows_sys::Win32::Foundation::{CloseHandle, ERROR_SUCCESS, HANDLE, LocalFree};
use windows_sys::Win32::Security::Authorization::{
    ConvertSidToStringSidW, GetSecurityInfo, SE_KERNEL_OBJECT,
};
use windows_sys::Win32::Security::{
    GetTokenInformation, OWNER_SECURITY_INFORMATION, PSECURITY_DESCRIPTOR, PSID,
    TOKEN_INFORMATION_CLASS, TOKEN_OWNER, TOKEN_QUERY, TOKEN_USER, TokenOwner, TokenUser,
};
use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

use crate::platform::app_lock::OwnIdentity;

/// A SID in its string form, the one both sides of an owner check compare.
pub(super) fn sid_string(sid: PSID) -> Option<String> {
    // SAFETY: sid points into a buffer the caller keeps alive; the string
    // allocation is released before returning.
    unsafe {
        let mut sid_str: *mut u16 = ptr::null_mut();
        if ConvertSidToStringSidW(sid, &mut sid_str) == 0 {
            return None;
        }
        let mut len = 0usize;
        while *sid_str.add(len) != 0 {
            len += 1;
        }
        let s = OsString::from_wide(std::slice::from_raw_parts(sid_str, len))
            .to_string_lossy()
            .into_owned();
        LocalFree(sid_str.cast());
        Some(s)
    }
}

/// One token information class, in a buffer sized by the sizing call.
fn token_info(token: HANDLE, class: TOKEN_INFORMATION_CLASS) -> Option<Vec<u8>> {
    let mut needed: u32 = 0;
    // SAFETY: a live token handle; the sizing call returns FALSE, we only want `needed`.
    unsafe { GetTokenInformation(token, class, ptr::null_mut(), 0, &mut needed) };
    if needed == 0 {
        return None;
    }
    let mut buf = vec![0u8; needed as usize];
    // SAFETY: buf holds `needed` bytes and outlives the call.
    let ok =
        unsafe { GetTokenInformation(token, class, buf.as_mut_ptr().cast(), needed, &mut needed) };
    (ok != 0).then_some(buf)
}

/// Our token, queried once: its user, whose SID bounds the namespace and scopes
/// every name here, and the string forms of that user and of the owner the token
/// stamps on what it creates. `None` on failure (fail open).
pub(super) fn own_identity() -> Option<(OwnIdentity, OwnUser)> {
    let mut token: HANDLE = ptr::null_mut();
    // SAFETY: our own process token, queried then closed once.
    if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
        return None;
    }
    let user = token_info(token, TokenUser);
    let owner = token_info(token, TokenOwner);
    // SAFETY: the token handle opened above, closed once.
    unsafe { CloseHandle(token) };
    let user = OwnUser(user?);
    // SAFETY: a buffer GetTokenInformation(TokenOwner) filled, alive until the
    // conversion returns. Read unaligned: a `Vec<u8>` promises no more.
    let default_owner =
        sid_string(unsafe { ptr::read_unaligned(owner?.as_ptr().cast::<TOKEN_OWNER>()).Owner })?;
    let identity = OwnIdentity {
        user: sid_string(user.sid())?,
        default_owner,
    };
    Some((identity, user))
}

/// Our token's `TOKEN_USER`. Only `own_identity` builds one, from a buffer the
/// kernel filled for that class.
pub(super) struct OwnUser(Vec<u8>);

impl OwnUser {
    /// The SID inside, valid while `self` lives.
    pub(super) fn sid(&self) -> PSID {
        // SAFETY: `own_identity` is the only constructor, and it keeps only a
        // buffer GetTokenInformation(TokenUser) filled. Read unaligned: a
        // `Vec<u8>` promises no more.
        unsafe {
            ptr::read_unaligned(self.0.as_ptr().cast::<TOKEN_USER>())
                .User
                .Sid
        }
    }
}

/// The owner the kernel keeps on the object behind `handle`. Needs READ_CONTROL,
/// which GENERIC_WRITE carries.
pub(super) fn owner_sid(handle: HANDLE) -> Option<String> {
    let mut owner: PSID = ptr::null_mut();
    let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
    // SAFETY: a live handle; the descriptor is allocated by the call.
    let rc = unsafe {
        GetSecurityInfo(
            handle,
            SE_KERNEL_OBJECT,
            OWNER_SECURITY_INFORMATION,
            &mut owner,
            ptr::null_mut(),
            ptr::null_mut(),
            ptr::null_mut(),
            &mut descriptor,
        )
    };
    if rc != ERROR_SUCCESS {
        return None;
    }
    let sid = sid_string(owner);
    // SAFETY: the descriptor `owner` points into, freed once after the conversion.
    unsafe { LocalFree(descriptor.cast()) };
    sid
}
