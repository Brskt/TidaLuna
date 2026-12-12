//! The lock an update holds on its install folder on Linux, from before it touches a file until it
//! relaunches the app: a `flock` on the folder itself, dropped by the OS with its holder. An app
//! starting meanwhile reads it. Windows has the updater's install mutex instead.
//!
//! Shared by `#[path]` with the `updater` crate: keep this file free of anything from either crate.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

pub(crate) struct InstallLock {
    _dir: File,
}

/// `Ok(None)` while another process holds it. The folder is locked rather than a file in it: a
/// file another user created there (root) would refuse this user's open, and the folder takes no
/// write right.
pub(crate) fn try_acquire_in(app_dir: &Path) -> io::Result<Option<InstallLock>> {
    let dir = File::open(app_dir)?;
    match dir.try_lock() {
        Ok(()) => Ok(Some(InstallLock { _dir: dir })),
        Err(TryLockError::WouldBlock) => Ok(None),
        Err(TryLockError::Error(e)) => Err(e),
    }
}
