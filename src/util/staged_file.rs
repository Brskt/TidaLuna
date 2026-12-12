//! Files written beside their destination, then renamed onto it. A hard kill between the two
//! leaves the temporary file behind. Its writer holds a lock on it for its whole life, which the
//! OS drops with the process: a sweep takes back only what it can lock, whoever else is running.

use std::fs::{File, TryLockError};
use std::io;
use std::path::Path;

const STAGED_PREFIX: &str = ".tidalunar-staged-";

/// Creations a sweep may take back before the lock lands, before staging gives up.
const STAGE_ATTEMPTS: u32 = 8;

/// A temporary file in `dir`, locked for as long as its handle lives. The lock comes after the
/// create, and the file is checked still there under it: a sweep that took it in between shows,
/// and another name is tried. Where the filesystem takes no lock the file goes on unlocked.
pub(crate) fn stage_in(dir: &Path) -> io::Result<tempfile::NamedTempFile> {
    for _ in 0..STAGE_ATTEMPTS {
        let staged = tempfile::Builder::new()
            .prefix(STAGED_PREFIX)
            .tempfile_in(dir)?;
        match lock_mark(staged.as_file()) {
            Ok(()) if staged.path().exists() => return Ok(staged),
            Err(TryLockError::Error(_)) => return Ok(staged),
            Ok(()) | Err(TryLockError::WouldBlock) => {}
        }
    }
    Err(io::Error::other(
        "a sweep took every staged file before its lock",
    ))
}

/// Offset of the writer's lock on Windows, 2^62, past the end of any file written here.
#[cfg(windows)]
const MARK_OFFSET_HIGH: u32 = 1 << 30;

/// The writer's lock: one byte past the data on Windows, where a lock also bars reads of its range
/// and the file is read once renamed with its handle still open. A sweep's whole-file lock
/// overlaps it.
#[cfg(windows)]
fn lock_mark(file: &File) -> Result<(), TryLockError> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::ERROR_LOCK_VIOLATION;
    use windows_sys::Win32::Storage::FileSystem::{
        LOCKFILE_EXCLUSIVE_LOCK, LOCKFILE_FAIL_IMMEDIATELY, LockFileEx,
    };
    use windows_sys::Win32::System::IO::{OVERLAPPED, OVERLAPPED_0, OVERLAPPED_0_0};

    let mut at = OVERLAPPED {
        Anonymous: OVERLAPPED_0 {
            Anonymous: OVERLAPPED_0_0 {
                Offset: 0,
                OffsetHigh: MARK_OFFSET_HIGH,
            },
        },
        ..Default::default()
    };
    // SAFETY: the handle is borrowed from `file`, open for the whole call; `at` is a local that
    // outlives it, and FAIL_IMMEDIATELY makes the call return before using it again.
    let locked = unsafe {
        LockFileEx(
            file.as_raw_handle(),
            LOCKFILE_EXCLUSIVE_LOCK | LOCKFILE_FAIL_IMMEDIATELY,
            0,
            1,
            0,
            &mut at,
        )
    };
    if locked != 0 {
        return Ok(());
    }
    let e = io::Error::last_os_error();
    if e.raw_os_error() == Some(ERROR_LOCK_VIOLATION as i32) {
        Err(TryLockError::WouldBlock)
    } else {
        Err(TryLockError::Error(e))
    }
}

/// Elsewhere a lock bars no read, and covers the whole file.
#[cfg(not(windows))]
fn lock_mark(file: &File) -> Result<(), TryLockError> {
    file.try_lock()
}

/// What a sweep's lock on a staged file tells of its writer.
pub(crate) enum Writer {
    /// The sweep holds the lock now.
    Gone,
    Live,
    /// The filesystem takes no lock: a live writer's file and a dead one's look alike.
    Unknown(io::Error),
}

impl From<Result<(), TryLockError>> for Writer {
    fn from(locked: Result<(), TryLockError>) -> Self {
        match locked {
            Ok(()) => Self::Gone,
            Err(TryLockError::WouldBlock) => Self::Live,
            Err(TryLockError::Error(e)) => Self::Unknown(e),
        }
    }
}

/// Removes `path` once its writer is gone, under a lock of its own: the writer's check then finds
/// it gone. Any other answer keeps the file.
pub(crate) fn remove_if_unheld(path: &Path) -> io::Result<Writer> {
    let file = File::options().read(true).write(true).open(path)?;
    let writer = Writer::from(file.try_lock());
    if matches!(writer, Writer::Gone) {
        std::fs::remove_file(path)?;
    }
    Ok(writer)
}

/// The files one sweep kept for want of a lock. Nothing the app holds tells them apart; they are
/// reported once per sweep, for their owner to clear.
#[derive(Default)]
pub(crate) struct Untestable {
    kept: u32,
    first: Option<io::Error>,
}

impl Untestable {
    /// True when the writer is gone.
    pub(crate) fn tally(&mut self, writer: Writer) -> bool {
        match writer {
            Writer::Gone => true,
            Writer::Live => false,
            Writer::Unknown(e) => {
                self.kept += 1;
                self.first.get_or_insert(e);
                false
            }
        }
    }

    pub(crate) fn report(self, dir: &Path) {
        if let Some(e) = self.first {
            crate::verr!(
                "[STAGED] Kept {} leftover file(s) in {}: this filesystem takes no lock ({e}). \
                 Delete them while TidaLunar is closed",
                self.kept,
                dir.display()
            );
        }
    }
}

/// Removes the staged files a killed run left in `dir`: plain files only, none reached through a
/// link. `dir` itself may be one, a data folder its owner moved to another disk.
pub(crate) fn sweep_staged(dir: &Path) {
    if !std::fs::metadata(dir).is_ok_and(|meta| meta.is_dir()) {
        return;
    }
    let Ok(listing) = std::fs::read_dir(dir) else {
        return;
    };
    let mut untestable = Untestable::default();
    for entry in listing.flatten() {
        // Read from the entry, which does not follow a link.
        if !entry.file_type().is_ok_and(|kind| kind.is_file())
            || !is_staged_name(&entry.file_name().to_string_lossy())
        {
            continue;
        }
        match remove_if_unheld(&entry.path()) {
            Ok(writer) => {
                untestable.tally(writer);
            }
            Err(e) => {
                crate::vprintln!("[STAGED] Could not remove {}: {e}", entry.path().display());
            }
        }
    }
    untestable.report(dir);
}

/// Ours by name. The bare `.tmp` and six alphanumerics is `tempfile`'s own, which staged files
/// carried before the prefix; no writer of this build locks one, nor creates one.
fn is_staged_name(name: &str) -> bool {
    name.starts_with(STAGED_PREFIX)
        || name
            .strip_prefix(".tmp")
            .is_some_and(|rest| rest.len() == 6 && rest.bytes().all(|b| b.is_ascii_alphanumeric()))
}

#[cfg(test)]
#[path = "../../tests/unit/util/staged_file.rs"]
mod tests;
