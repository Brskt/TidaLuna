//! The installer's wizard marker: a mutex the NSIS installer keeps in the install namespace from
//! `.onInit` until its install section starts. Read once the install lock is found held, to tell
//! an open installer, which nothing closes for the user, from the updater, which relaunches the app.

use windows_sys::Win32::Foundation::{CloseHandle, FALSE};
use windows_sys::Win32::System::Threading::{OpenMutexW, SYNCHRONIZATION_SYNCHRONIZE};

use super::install_lock::{NAMESPACE, UserNamespace, current_user};

/// The installer names it too (`WIZARD_MARKER` in installer/windows/tidalunar.nsi): the two must
/// match.
const WIZARD_LEAF: &str = "Wizard";

/// True while the installer shows its wizard pages. Any failure reads as false: the launch then
/// leaves in silence, as it did before the marker. Call it with no install lock held, whose
/// namespace this process could not open twice.
pub(super) fn is_open() -> bool {
    let Ok(user) = current_user() else {
        return false;
    };
    let Ok(_namespace) = UserNamespace::open(&user) else {
        return false;
    };
    let name = crate::platform::wide(&format!("{NAMESPACE}\\{WIZARD_LEAF}"));
    // SAFETY: `name` is NUL-terminated and outlives the call.
    let marker = unsafe { OpenMutexW(SYNCHRONIZATION_SYNCHRONIZE, FALSE, name.as_ptr()) };
    if marker.is_null() {
        return false;
    }
    // SAFETY: a handle this call opened, closed once.
    unsafe { CloseHandle(marker) };
    true
}
