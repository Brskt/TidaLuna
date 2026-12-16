//! The apply's transaction journal. The helper writes it once its plan is made and before its first
//! rename, and whoever undoes an apply writes one naming what is still owed. It goes away only once
//! every file it names is resolved, by whoever finds it under the install lock: the helper for its
//! own apply, the app at boot for a dead one's. Only the installer may drop it unresolved, on the
//! user's answer. Never add a state: an older reader treats an unknown one as a reason to refuse.

use std::fs;
use std::io::{self, Write};
use std::path::Path;
use std::sync::atomic::{AtomicU32, Ordering};
use std::thread;
use std::time::Duration;

use serde::{Deserialize, Serialize};

use crate::fsutil::is_safe_relative_path;
use crate::names::{ASIDE_PREFIX, JOURNAL_FILE, JOURNAL_TMP, MANIFEST_FILE};
use crate::wire::Manifest;

#[derive(Serialize, Deserialize, Debug, Clone, Copy, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum JournalState {
    /// Files may be half swapped: undo every entry.
    Pending,
    /// Every file is in place: only backups and obsolete files remain to delete.
    Committed,
    /// Written by a build newer than this one.
    #[serde(other)]
    Unknown,
}

#[derive(Serialize, Deserialize)]
pub struct Journal {
    pub version: String,
    pub state: JournalState,
    pub files: Vec<JournalFile>,
    #[serde(default)]
    pub deleted_files: Vec<String>,
    /// What an earlier apply left to delete, still owed if this one is undone. Written only while
    /// pending; an older reader ignores it and loses that debt.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub carried: Vec<String>,
}

#[derive(Serialize, Deserialize, Clone)]
pub struct JournalFile {
    pub path: String,
    pub backup: String,
    /// No file stood at `path` before the apply.
    #[serde(default)]
    pub is_new: bool,
}

/// What the install folder holds in place of the journal.
pub enum Found {
    Absent,
    /// Kept: it may name files to restore.
    Unreadable(io::Error),
    /// Empty or not a journal. The pending write precedes the first rename and the committed one
    /// follows the last: a torn journal names nothing to restore, and the install is whole.
    Torn,
    Journal(Journal),
}

/// A file the resolution could not settle.
#[derive(Debug)]
pub struct Unresolved {
    pub path: String,
    pub error: io::Error,
}

/// A new image the rollback could not replace, moved off `path` for the backup to take its place.
#[derive(Debug)]
pub struct Aside {
    pub path: String,
    /// Relative to the install folder, under [`ASIDE_PREFIX`].
    pub name: String,
}

pub enum Resolution {
    /// Nothing the journal names is left: delete it.
    Done,
    /// The rollback restored the install, but new images it could not replace were moved aside;
    /// they are owed like leftovers.
    PutBack(Vec<Aside>),
    /// The install is whole, but files it should have deleted are still there.
    Leftovers(Vec<Unresolved>),
    /// The install mixes two versions.
    Inconsistent(Vec<Unresolved>),
    /// A state this build does not know.
    Unknown,
}

/// What a power cut keeps of a journal [`write`] put in place.
#[must_use]
pub enum Landed {
    /// The filesystem took the flush of the folder entry, or has none to offer (Windows).
    Durable,
    /// Readers see the new journal; after a power cut the old one may be back.
    NameNotFlushed(io::Error),
}

impl Landed {
    /// The flush failed for a reason other than the filesystem not offering one: after a power cut,
    /// the renames that follow may survive while the new journal does not.
    pub fn flush_failed(&self) -> Option<&io::Error> {
        match self {
            Landed::NameNotFlushed(e) if !flush_unsupported(e) => Some(e),
            _ => None,
        }
    }
}

/// EINVAL is the kernel's answer for a filesystem without a folder flush (`fs/sync.c`, vboxsf);
/// ENOSYS and ENOTSUP map to `Unsupported`.
fn flush_unsupported(e: &io::Error) -> bool {
    matches!(
        e.kind(),
        io::ErrorKind::InvalidInput | io::ErrorKind::Unsupported
    )
}

/// A rename onto the journal is tried this many times: an antivirus holding the old journal open
/// refuses the replacement until it lets go.
const WRITE_TRIES: u32 = 5;
const WRITE_PAUSE: Duration = Duration::from_millis(200);

pub fn read(app_dir: &Path) -> Found {
    match fs::read(app_dir.join(JOURNAL_FILE)) {
        Ok(bytes) => match serde_json::from_slice(&bytes) {
            Ok(journal) => Found::Journal(journal),
            Err(_) => Found::Torn,
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => Found::Absent,
        Err(e) => Found::Unreadable(e),
    }
}

/// Replace the journal whole: a reader sees the old one or the new one, never a mix. `Err` leaves
/// the old one in place; past the rename, a failure only costs durability.
pub fn write(app_dir: &Path, journal: &Journal) -> io::Result<Landed> {
    write_with(app_dir, journal, flush_dir)
}

fn write_with(
    app_dir: &Path,
    journal: &Journal,
    flush: impl FnOnce(&Path) -> io::Result<()>,
) -> io::Result<Landed> {
    let tmp = app_dir.join(JOURNAL_TMP);
    let bytes = serde_json::to_vec_pretty(journal)?;
    {
        let mut file = fs::File::create(&tmp)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    let target = app_dir.join(JOURNAL_FILE);
    let mut tries = 1;
    loop {
        match fs::rename(&tmp, &target) {
            Ok(()) => break,
            Err(_) if tries < WRITE_TRIES => {
                tries += 1;
                thread::sleep(WRITE_PAUSE);
            }
            Err(e) => return Err(e),
        }
    }
    Ok(match flush(app_dir) {
        Ok(()) => Landed::Durable,
        Err(e) => Landed::NameNotFlushed(e),
    })
}

/// The rename is durable only once the folder entry is.
#[cfg(unix)]
fn flush_dir(dir: &Path) -> io::Result<()> {
    flush_dir_with(|| fs::File::open(dir), |d| d.sync_all())
}

/// Windows documents no way to flush a folder.
#[cfg(not(unix))]
fn flush_dir(_: &Path) -> io::Result<()> {
    Ok(())
}

/// A folder this process may write but not open (`-wx`) is tolerated like a filesystem without a
/// flush, as PostgreSQL's `fsync_fname_ext` does; a refused flush itself stays an error.
#[cfg(any(unix, test))]
fn flush_dir_with<H>(
    open: impl FnOnce() -> io::Result<H>,
    sync: impl FnOnce(H) -> io::Result<()>,
) -> io::Result<()> {
    match open() {
        Ok(dir) => sync(dir),
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => Err(io::Error::new(
            io::ErrorKind::Unsupported,
            format!("install folder not opened to flush it: {e}"),
        )),
        Err(e) => Err(e),
    }
}

/// Delete the images earlier rollbacks set aside: new images no rollback reads. One that a
/// process still maps cannot be deleted and waits for the next sweep.
pub fn sweep_asides(app_dir: &Path) -> Vec<Unresolved> {
    let mut failed = Vec::new();
    let entries = match fs::read_dir(app_dir) {
        Ok(entries) => entries,
        Err(error) => {
            failed.push(Unresolved {
                path: ".".to_owned(),
                error,
            });
            return failed;
        }
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let Some(name) = name.to_str() else { continue };
        if name.starts_with(ASIDE_PREFIX) && entry.file_type().is_ok_and(|t| t.is_file()) {
            settle(&mut failed, name, fs::remove_file(entry.path()));
        }
    }
    failed
}

/// Delete the journal and a temporary one a killed write left.
pub fn discard(app_dir: &Path) -> io::Result<()> {
    for name in [JOURNAL_FILE, JOURNAL_TMP] {
        match fs::remove_file(app_dir.join(name)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => return Err(e),
            _ => {}
        }
    }
    Ok(())
}

impl Journal {
    /// A committed journal that only names files to delete.
    pub fn debt(version: &str, mut deleted: Vec<String>) -> Journal {
        deleted.sort_unstable();
        deleted.dedup();
        Journal {
            version: version.to_owned(),
            state: JournalState::Committed,
            files: Vec::new(),
            deleted_files: deleted,
            carried: Vec::new(),
        }
    }

    /// Mark this pending journal committed once every file is in place. `deleted_files` already
    /// holds the carried debt, minus what the release being installed ships; `carried` is cleared.
    pub fn commit(self) -> Journal {
        Journal {
            state: JournalState::Committed,
            carried: Vec::new(),
            ..self
        }
    }

    /// What this journal still owes once [`Journal::resolve`] undid it: the debt it carried and the
    /// images set aside. `None` when nothing is owed, or when it is not pending: a committed
    /// journal is never undone.
    pub fn debt_after_undo(&self, asides: &[Aside]) -> Option<Journal> {
        if self.state != JournalState::Pending {
            return None;
        }
        let owed: Vec<String> = self
            .carried
            .iter()
            .cloned()
            .chain(asides.iter().map(|a| a.name.clone()))
            .collect();
        (!owed.is_empty()).then(|| Journal::debt(&self.version, owed))
    }

    /// Undo a pending apply or finish a committed one. Safe to run again: what is already done
    /// reads as resolved. Every entry is tried, the failed ones reported. Entries whose paths
    /// leave `app_dir` are skipped: the journal is unsigned state on disk.
    pub fn resolve(&self, app_dir: &Path) -> Resolution {
        match self.state {
            JournalState::Pending => {
                let (failed, asides) = self.roll_back(app_dir);
                if !failed.is_empty() {
                    Resolution::Inconsistent(failed)
                } else if !asides.is_empty() {
                    Resolution::PutBack(asides)
                } else {
                    Resolution::Done
                }
            }
            JournalState::Committed => {
                let failed = self.finish(app_dir);
                if failed.is_empty() {
                    Resolution::Done
                } else {
                    Resolution::Leftovers(failed)
                }
            }
            JournalState::Unknown => Resolution::Unknown,
        }
    }

    fn roll_back(&self, app_dir: &Path) -> (Vec<Unresolved>, Vec<Aside>) {
        let mut failed = Vec::new();
        let mut asides = Vec::new();
        for jf in &self.files {
            if !is_safe_relative_path(&jf.path, app_dir) {
                continue;
            }
            let original = app_dir.join(&jf.path);
            let backup = if jf.is_new {
                None
            } else if is_safe_relative_path(&jf.backup, app_dir) {
                Some(app_dir.join(&jf.backup))
            } else {
                continue;
            };
            let undone = match &backup {
                None => fs::remove_file(&original),
                // Over the new file, not after deleting it: a failed rename leaves no gap. A
                // missing backup is a file never swapped, or one already put back.
                Some(backup) => fs::rename(backup, &original),
            };
            match undone {
                // A mapped image refuses replacement and deletion, not a move.
                Err(e) if e.kind() == io::ErrorKind::PermissionDenied && original.is_file() => {
                    match set_aside(app_dir, &original, backup.as_deref()) {
                        Ok(name) => asides.push(Aside {
                            path: jf.path.clone(),
                            name,
                        }),
                        Err(aside) => failed.push(Unresolved {
                            path: jf.path.clone(),
                            error: io::Error::new(
                                aside.kind(),
                                format!("{e}; setting it aside failed: {aside}"),
                            ),
                        }),
                    }
                }
                other => settle(&mut failed, &jf.path, other),
            }
        }
        (failed, asides)
    }

    fn finish(&self, app_dir: &Path) -> Vec<Unresolved> {
        let mut failed = Vec::new();
        for JournalFile { backup, .. } in &self.files {
            if is_safe_relative_path(backup, app_dir) {
                settle(&mut failed, backup, fs::remove_file(app_dir.join(backup)));
            }
        }
        self.delete_obsolete(app_dir, &mut failed);
        failed
    }

    /// A leftover can keep this journal past its apply, and another version may be unpacked over
    /// the folder by then. What the installed manifest lists is live and stays; while it cannot
    /// be read, every file stays owed.
    fn delete_obsolete(&self, app_dir: &Path, failed: &mut Vec<Unresolved>) {
        if self.deleted_files.is_empty() {
            return;
        }
        let owed = self
            .deleted_files
            .iter()
            .filter(|path| is_safe_relative_path(path, app_dir));
        match Manifest::load(&app_dir.join(MANIFEST_FILE)) {
            Ok(installed) => {
                for path in owed {
                    if !installed.as_ref().is_some_and(|m| m.ships(path)) {
                        settle(failed, path, fs::remove_file(app_dir.join(path)));
                    }
                }
            }
            Err(e) => failed.extend(owed.map(|path| Unresolved {
                path: path.clone(),
                error: io::Error::new(e.kind(), format!("installed manifest unusable: {e}")),
            })),
        }
    }
}

/// Move the new image at `original` under a fresh aside name, then the backup into its place. A
/// failed second rename puts the image back: a missing file is worse than a mixed install.
fn set_aside(app_dir: &Path, original: &Path, backup: Option<&Path>) -> io::Result<String> {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    let name = format!(
        "{ASIDE_PREFIX}{}.{}",
        std::process::id(),
        SEQ.fetch_add(1, Ordering::Relaxed)
    );
    let aside = app_dir.join(&name);
    fs::rename(original, &aside)?;
    if let Some(backup) = backup
        && let Err(e) = fs::rename(backup, original)
    {
        return Err(match fs::rename(&aside, original) {
            Ok(()) => e,
            Err(back) => io::Error::new(
                e.kind(),
                format!("{e}; the new file stays at {name}: {back}"),
            ),
        });
    }
    Ok(name)
}

/// Gone already counts as done.
fn settle(failed: &mut Vec<Unresolved>, path: &str, outcome: io::Result<()>) {
    if let Err(error) = outcome
        && error.kind() != io::ErrorKind::NotFound
    {
        failed.push(Unresolved {
            path: path.to_owned(),
            error,
        });
    }
}

#[cfg(test)]
#[path = "../tests/unit/journal.rs"]
mod tests;
