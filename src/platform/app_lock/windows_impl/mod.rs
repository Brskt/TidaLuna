mod hand_off;
mod holder;
mod identity;
mod namespace;
mod pipe;

pub(super) use holder::Closer;

use std::ptr;
use std::sync::{Arc, OnceLock};

use windows_sys::Win32::Foundation::{
    CloseHandle, FALSE, GetLastError, HANDLE, WAIT_ABANDONED, WAIT_OBJECT_0,
};
use windows_sys::Win32::System::Threading::{CreateMutexW, WaitForSingleObject};

use crate::platform::wide;

use super::{AppLock, LinkChannel, OwnIdentity, Unguarded, Unserved};
use hand_off::{HandedOff, hand_off, handoff_deadline};
use holder::first_instance;
use identity::own_identity;
use namespace::{UserNamespace, in_namespace};

/// The namespace the lock and the focus event live in, named by its boundary:
/// an alias is only this process's prefix for it, and two boundaries of one
/// name and SID are one namespace.
const NAMESPACE: &str = "TidaLunarApp";
pub(super) const LOCK_LEAF: &str = "Lock";
const FOCUS_LEAF: &str = "Focus";
/// Names earlier builds use. Any account can claim a `Global\` name, which
/// rules them out as the lock. Held anyway for an earlier build launched later
/// to find; probed to avoid starting beside one that runs.
const LEGACY_LOCK_PREFIX: &str = "Global\\TidaLunarAppLock-";
const LEGACY_FOCUS_PREFIX: &str = "Global\\TidaLunarAppFocus-";
/// The event carries no data; a deep link needs its own channel. Named per
/// SID like the other two, keeping one user's links out of another's session.
const LINK_PIPE_PREFIX: &str = "\\\\.\\pipe\\TidaLunarAppLink-";

/// Releases the lock on drop; a null handle (fail-open) is a no-op. Also holds
/// the legacy mutex and the namespace, which drops after `drop` closes both.
pub(super) struct MutexGuard {
    handle: HANDLE,
    legacy: HANDLE,
    _namespace: Option<UserNamespace>,
}

impl Drop for MutexGuard {
    fn drop(&mut self) {
        // SAFETY: each handle is null (no-op) or a live CreateMutexW handle we
        // close once.
        unsafe {
            for handle in [self.handle, self.legacy] {
                if !handle.is_null() {
                    CloseHandle(handle);
                }
            }
        }
    }
}

fn disabled(cause: Unguarded) -> Option<AppLock> {
    Some(AppLock {
        _mutex: MutexGuard {
            handle: ptr::null_mut(),
            legacy: ptr::null_mut(),
            _namespace: None,
        },
        link: LinkChannel::NotAttempted,
        closer: None,
        unserved: vec![Unserved::Unguarded(cause)],
    })
}

/// Every name the guard claims: a test can pass ones that meet no running app.
pub(super) struct Names {
    pub(super) namespace: String,
    pub(super) pipe: Vec<u16>,
    pub(super) legacy_lock: Vec<u16>,
    pub(super) legacy_focus: Vec<u16>,
}

impl Names {
    fn of(own: &OwnIdentity) -> Self {
        Self {
            namespace: NAMESPACE.to_owned(),
            pipe: wide(&format!("{LINK_PIPE_PREFIX}{}", own.user)),
            legacy_lock: wide(&format!("{LEGACY_LOCK_PREFIX}{}", own.user)),
            legacy_focus: wide(&format!("{LEGACY_FOCUS_PREFIX}{}", own.user)),
        }
    }
}

pub(super) fn acquire_or_signal(url: Option<&str>) -> Option<AppLock> {
    let lock = acquire_with(url, Names::of)?;
    if let Some(closer) = &lock.closer {
        let _ = CLOSER.set(Arc::clone(closer));
    }
    Some(lock)
}

/// `acquire_or_signal` on the given names, free of a running app's.
///
/// A launch that finds the lock taken either hands over and leaves, or, once
/// the holder's pipe is gone because it is leaving, waits for the lock and
/// becomes the holder, its own link still to be shown. The pipe and the lock
/// share one deadline.
pub(super) fn acquire_with(
    url: Option<&str>,
    names: impl FnOnce(&OwnIdentity) -> Names,
) -> Option<AppLock> {
    let Some((own, user)) = own_identity() else {
        return disabled(Unguarded::Identity);
    };
    let names = names(&own);
    let namespace = match UserNamespace::open(&names.namespace, user.sid()) {
        Ok(namespace) => namespace,
        Err(error) => return disabled(Unguarded::Namespace(error)),
    };
    let attributes = namespace.attributes();
    let lock_name = in_namespace(&names.namespace, LOCK_LEAF);
    let focus_name = in_namespace(&names.namespace, FOCUS_LEAF);

    // SAFETY: lock_name is NUL-terminated UTF-16; returns an owned handle or null.
    let mutex = unsafe { CreateMutexW(&attributes, FALSE, lock_name.as_ptr()) };
    if mutex.is_null() {
        // SAFETY: reads this thread's last error, set by the call above.
        return disabled(Unguarded::Mutex(unsafe { GetLastError() }));
    }

    // SAFETY: mutex is a live handle; the wait is thread-safe.
    let wait = unsafe { WaitForSingleObject(mutex, 0) };
    if wait == WAIT_OBJECT_0 || wait == WAIT_ABANDONED {
        return first_instance(url, mutex, namespace, &names, &own);
    }

    match hand_off(
        url,
        &names.pipe,
        &own,
        &focus_name,
        Some(mutex),
        handoff_deadline(),
    ) {
        HandedOff::Owner => first_instance(url, mutex, namespace, &names, &own),
        HandedOff::Left => {
            // SAFETY: release our handle, letting the kernel reap the object on owner exit.
            unsafe { CloseHandle(mutex) };
            None
        }
    }
}

/// The closer of the lock `acquire_or_signal` handed out, for the sites that
/// have no handle on it, the lock being a local of `main`.
static CLOSER: OnceLock<Arc<Closer>> = OnceLock::new();

pub(super) fn close_channel() {
    if let Some(closer) = CLOSER.get() {
        closer.close();
    }
}

pub(super) fn shut_channel() {
    if let Some(closer) = CLOSER.get() {
        closer.stop();
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/platform/app_lock/windows_impl.rs"]
mod tests;
