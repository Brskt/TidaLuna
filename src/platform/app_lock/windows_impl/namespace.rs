//! The private namespace that keeps the lock and the focus event out of other accounts' reach.

use std::ptr;

use windows_sys::Win32::Foundation::{
    ERROR_ALREADY_EXISTS, FALSE, GetLastError, HANDLE, LocalFree, WIN32_ERROR,
};
use windows_sys::Win32::Security::Authorization::{
    ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
};
use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, PSID, SECURITY_ATTRIBUTES};
use windows_sys::Win32::System::Threading::{
    AddSIDToBoundaryDescriptor, ClosePrivateNamespace, CreateBoundaryDescriptorW,
    CreatePrivateNamespaceW, DeleteBoundaryDescriptor, OpenPrivateNamespaceW,
};

use super::identity::sid_string;
use crate::platform::wide;

/// A private namespace bounded by this account's SID, open while this value
/// lives. No other account can create it (its token lacks the SID) nor open it
/// (the descriptor grants only this account and SYSTEM). One per process: a
/// process that holds it cannot open it again (`ERROR_DUP_NAME`).
pub(super) struct UserNamespace {
    handle: HANDLE,
    descriptor: PSECURITY_DESCRIPTOR,
}

impl UserNamespace {
    /// Create-or-open. The kernel refuses a boundary naming a SID absent from
    /// our token. The descriptor grants the same `sid`, so the two cannot
    /// disagree. The error is the failing call's, read before any clean-up.
    pub(super) fn open(name: &str, sid: PSID) -> Result<Self, WIN32_ERROR> {
        // SAFETY: reads this thread's last error, each call site right after
        // the call that failed.
        let last_error = || unsafe { GetLastError() };
        let sid_text = sid_string(sid).ok_or_else(last_error)?;
        let sddl = wide(&format!("D:P(A;;GA;;;{sid_text})(A;;GA;;;SY)"));
        let mut descriptor: PSECURITY_DESCRIPTOR = ptr::null_mut();
        // SAFETY: NUL-terminated SDDL; the call allocates the descriptor, which
        // Drop or the failure path below frees.
        if unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &mut descriptor,
                ptr::null_mut(),
            )
        } == 0
        {
            return Err(last_error());
        }
        let name = wide(name);
        // SAFETY: NUL-terminated name; the boundary is deleted before returning.
        let mut boundary = unsafe { CreateBoundaryDescriptorW(name.as_ptr(), 0) };
        let opened = if boundary.is_null() {
            Err(last_error())
        } else {
            // SAFETY: a live boundary; `sid` points into a buffer the caller
            // keeps alive.
            let bounded = unsafe { AddSIDToBoundaryDescriptor(&mut boundary, sid) } != 0;
            let handle = if bounded {
                create_or_open(&attributes_of(descriptor), boundary, &name)
            } else {
                ptr::null_mut()
            };
            let opened = if handle.is_null() {
                Err(last_error())
            } else {
                Ok(handle)
            };
            // SAFETY: the boundary created above, deleted once.
            unsafe { DeleteBoundaryDescriptor(boundary) };
            opened
        };
        opened
            .map(|handle| Self { handle, descriptor })
            .inspect_err(|_| {
                // SAFETY: the descriptor converted above, freed once.
                unsafe { LocalFree(descriptor.cast()) };
            })
    }

    /// What every object in the namespace is created with, letting the
    /// limited and elevated halves of one account open what either made.
    pub(super) fn attributes(&self) -> SECURITY_ATTRIBUTES {
        attributes_of(self.descriptor)
    }
}

impl Drop for UserNamespace {
    fn drop(&mut self) {
        // SAFETY: our handle, closed once and not destroyed, so another
        // holder's objects stay reachable; then the descriptor we allocated.
        unsafe {
            ClosePrivateNamespace(self.handle, 0);
            LocalFree(self.descriptor.cast());
        }
    }
}

fn attributes_of(descriptor: PSECURITY_DESCRIPTOR) -> SECURITY_ATTRIBUTES {
    SECURITY_ATTRIBUTES {
        nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
        lpSecurityDescriptor: descriptor,
        bInheritHandle: FALSE,
    }
}

/// One retry covers a namespace its last holder closed between our create and
/// our open.
fn create_or_open(attributes: &SECURITY_ATTRIBUTES, boundary: HANDLE, name: &[u16]) -> HANDLE {
    for _ in 0..2 {
        // SAFETY: the attributes, boundary and name outlive the call.
        let created = unsafe { CreatePrivateNamespaceW(attributes, boundary, name.as_ptr()) };
        // SAFETY: reads this thread's last error, set by the call above.
        if !created.is_null() || unsafe { GetLastError() } != ERROR_ALREADY_EXISTS {
            return created;
        }
        // SAFETY: as above.
        let opened = unsafe { OpenPrivateNamespaceW(boundary, name.as_ptr()) };
        if !opened.is_null() {
            return opened;
        }
    }
    ptr::null_mut()
}

/// `leaf` inside the namespace `ns`, which `UserNamespace::open` registers
/// under its own name as the alias.
pub(super) fn in_namespace(ns: &str, leaf: &str) -> Vec<u16> {
    wide(&format!("{ns}\\{leaf}"))
}
