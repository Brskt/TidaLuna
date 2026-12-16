//! The scan's path holds only a whole update. A download works in its own folder, renamed there
//! under the updater's lock; a staging leaves it under that lock before its deletion. A path
//! shared by name would let a scan adopt, or an extraction refill, a staging on its way out.

use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::Context;
use updater_contract::{Manifest, STAGING_DIR, manifest_asset_name};

use super::util::{exe_dir, is_newer};
use crate::util::staged_file::{Untestable, Writer, remove_if_unheld};

/// What a retired staging is renamed to. The live [`STAGING_DIR`] is shorter than this prefix, and
/// a sweep on the prefix never matches it; matching the staging takes its exact name.
const TRASH_PREFIX: &str = ".update-staging.trash-";

/// Where a download works until it is promoted to [`STAGING_DIR`]. It needs its own name: an
/// extraction outlives its download, and under a shared name it would write into the next staging.
const ATTEMPT_PREFIX: &str = ".update-staging.attempt-";

/// Beside each attempt folder, a file its download holds locked: the sweep of another instance
/// tells a live download from a dead one by it. Outside the folder, which an open file inside would
/// keep Windows from renaming.
const LOCK_SUFFIX: &str = ".lock";

/// How many attempt folders may exist at once, from creation until their deletion was tried. A
/// cancelled extraction runs to its end and each folder holds a whole tree; two leaves room for a
/// download to restart.
const MAX_LIVE_ATTEMPTS: usize = 2;

static LIVE_ATTEMPTS: AtomicUsize = AtomicUsize::new(0);

#[derive(Debug)]
pub(super) enum Retired {
    /// Moved aside whole: nothing is left at the scan's path, and a new download recreating it
    /// is safe from the deletion of this one.
    Renamed(PathBuf),
    /// The rename was refused (on Windows, a file in the tree held open) and only the manifest
    /// went: the rest is no longer adoptable, and is deleted by name after.
    ManifestRemoved,
    Nothing,
    /// Neither the rename nor the manifest's removal went through: the staging is still
    /// adoptable, and only the log records the failure.
    Stuck(io::Error),
}

pub(super) fn trash_name() -> String {
    unique_name(TRASH_PREFIX)
}

/// The timestamp keeps names from different processes apart; the counter does the same within
/// a process.
fn unique_name(prefix: &str) -> String {
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = SEQ.fetch_add(1, Ordering::Relaxed);
    format!("{prefix}{nanos:x}-{seq}")
}

/// A download's own folder, shared with the blocking work that writes it. Only whoever lets go of
/// it last deletes it: nothing writes into it after.
#[derive(Clone)]
pub(super) struct Attempt(Arc<AttemptDir>);

struct AttemptDir {
    app_dir: PathBuf,
    path: PathBuf,
    lock_path: PathBuf,
    lock: Option<fs::File>,
    slot: Option<LiveSlot>,
}

/// One of the [`MAX_LIVE_ATTEMPTS`] places, given back once its folder's deletion was tried.
struct LiveSlot(&'static AtomicUsize);

impl LiveSlot {
    fn take(live: &'static AtomicUsize) -> anyhow::Result<Self> {
        live.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
            (n < MAX_LIVE_ATTEMPTS).then_some(n + 1)
        })
        .map_err(|_| anyhow::anyhow!("an earlier download is still being stopped and deleted"))?;
        Ok(Self(live))
    }
}

impl Drop for LiveSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Attempt {
    /// A new folder in the install folder, or an error once too many are alive.
    pub(super) fn create(app_dir: &Path) -> anyhow::Result<Self> {
        Self::create_in(app_dir, &unique_name(ATTEMPT_PREFIX), &LIVE_ATTEMPTS)
    }

    fn create_in(app_dir: &Path, name: &str, live: &'static AtomicUsize) -> anyhow::Result<Self> {
        let slot = LiveSlot::take(live)?;
        let lock_path = app_dir.join(format!("{name}{LOCK_SUFFIX}"));
        let lock = hold_attempt_lock(&lock_path).context("lock staging dir")?;
        let path = app_dir.join(name);
        if let Err(e) = fs::create_dir(&path) {
            let _ = fs::remove_file(&lock_path);
            return Err(e).context("create staging dir");
        }
        Ok(Self(Arc::new(AttemptDir {
            app_dir: app_dir.to_path_buf(),
            path,
            lock_path,
            lock: Some(lock),
            slot: Some(slot),
        })))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0.path
    }
}

/// Created before the folder, then locked, then checked still there: a sweep that took it in
/// between shows, and this download stops rather than run unmarked. Where the filesystem takes no
/// lock it goes on unlocked.
fn hold_attempt_lock(path: &Path) -> io::Result<fs::File> {
    let file = fs::File::options()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)?;
    match file.try_lock() {
        Ok(()) if path.exists() => Ok(file),
        Err(std::fs::TryLockError::Error(_)) => Ok(file),
        Ok(()) | Err(std::fs::TryLockError::WouldBlock) => Err(io::Error::other(
            "a sweep took the staging lock before it was held",
        )),
    }
}

/// Runs slow disk work off the async worker it may be called on, or inline when no runtime
/// exists. Queued work the runtime drops at shutdown never runs; the launch sweep deletes the
/// folders it would have.
fn off_the_worker(work: impl FnOnce() + Send + 'static) {
    match tokio::runtime::Handle::try_current() {
        Ok(rt) => drop(rt.spawn_blocking(work)),
        Err(_) => work(),
    }
}

impl Drop for AttemptDir {
    /// A promoted attempt is no longer at its path. The slot is returned after the deletion: the
    /// cap counts trees still on disk, not owners.
    fn drop(&mut self) {
        let path = std::mem::take(&mut self.path);
        let lock_path = std::mem::take(&mut self.lock_path);
        let lock = self.lock.take();
        let slot = self.slot.take();
        off_the_worker(move || {
            if let Err(e) = fs::remove_dir_all(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                crate::verr!("[UPDATER] Unfinished staging {path:?} not deleted: {e}");
            }
            // The deletion tried, the mark goes: whatever is left of the folder is a sweep's now.
            let _ = fs::remove_file(&lock_path);
            drop(lock);
            drop(slot);
        });
    }
}

/// The tries at promoting one attempt, and what they set aside of the staging in place.
#[derive(Default)]
pub(super) struct Promotion {
    set_aside: Vec<Retirement>,
}

impl Promotion {
    /// Sets aside whatever holds [`STAGING_DIR`], then renames the attempt there, under the lock
    /// whose phase turns `Ready` with the rename. Between tries the path may sit empty; the
    /// phase, still `Downloading`, makes `take_staged` refuse whatever a scan finds.
    pub(super) fn try_once(&mut self, attempt: &Attempt) -> io::Result<()> {
        self.try_once_in(attempt, &trash_name())
    }

    fn try_once_in(&mut self, attempt: &Attempt, trash_name: &str) -> io::Result<()> {
        let dir = &attempt.0;
        let retired = retire_staging_in(&dir.app_dir, trash_name);
        if !matches!(retired, Retired::Nothing) {
            // A try that finds a staging in place supersedes the earlier reports of it; trash
            // folders stay.
            self.set_aside
                .retain(|r| matches!(r.retired, Retired::Renamed(_)));
            self.set_aside.push(Retirement {
                app_dir: dir.app_dir.clone(),
                retired,
            });
        }
        fs::rename(&dir.path, dir.app_dir.join(STAGING_DIR))
    }

    /// Deletes what the tries set aside. Once promoted, nothing is deleted by the staging's name,
    /// which is the update's now.
    pub(super) fn finish(mut self, promoted: bool, after: &str) {
        for retirement in std::mem::take(&mut self.set_aside) {
            if !promoted || matches!(retirement.retired, Retired::Renamed(_)) {
                retirement.finish(after);
            }
        }
    }
}

impl Drop for Promotion {
    /// Runs when `finish` never did, for instance because the download ended during a pause. Only
    /// trash folders go, each under a name of its own. A staging left without its manifest is
    /// retired by whatever stages next, or swept at the next launch.
    fn drop(&mut self) {
        let trashes: Vec<_> = self
            .set_aside
            .drain(..)
            .filter(|r| matches!(r.retired, Retired::Renamed(_)))
            .collect();
        if !trashes.is_empty() {
            off_the_worker(move || {
                for trash in trashes {
                    trash.finish("an abandoned promotion");
                }
            });
        }
    }
}

/// Takes the staging in `app_dir` out of the scan's view by renaming it to `trash_name`, or by
/// removing its manifest when the rename is refused; `Retired::Stuck` means neither worked.
pub(super) fn retire_staging_in(app_dir: &Path, trash_name: &str) -> Retired {
    let staging = app_dir.join(STAGING_DIR);
    let trash = app_dir.join(trash_name);
    match fs::rename(&staging, &trash) {
        Ok(()) => Retired::Renamed(trash),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Retired::Nothing,
        // A download not finished has no manifest yet: with or without one to remove, nothing is
        // left adoptable.
        Err(_) => match fs::remove_file(staging.join(manifest_asset_name())) {
            Ok(()) => Retired::ManifestRemoved,
            Err(e) if e.kind() == io::ErrorKind::NotFound => Retired::ManifestRemoved,
            Err(e) => Retired::Stuck(e),
        },
    }
}

/// A staging retired from the install folder, still to be deleted.
pub(super) struct Retirement {
    app_dir: PathBuf,
    retired: Retired,
}

/// To be called under the lock whose phase it frees.
pub(super) fn retire_staging() -> Option<Retirement> {
    let app_dir = exe_dir()?;
    let retired = retire_staging_in(&app_dir, &trash_name());
    Some(Retirement { app_dir, retired })
}

impl Retirement {
    /// Deletes what was set aside; `after` says why, for the log. Call it off the lock and off
    /// the async workers; the deletion is slow.
    pub(super) fn finish(self, after: &str) {
        finish_in(&self.app_dir, self.retired, after);
    }
}

fn finish_in(app_dir: &Path, retired: Retired, after: &str) {
    match retired {
        // A trash left behind is swept at the next launch.
        Retired::Renamed(trash) => {
            if let Err(e) = fs::remove_dir_all(&trash) {
                crate::verr!("[UPDATER] Staging set aside after {after} not deleted: {e}");
            }
        }
        // Deleted by name: a download that recreated the staging meanwhile can lose files to this.
        // The updater's `verify_delta_base` then refuses a lost file whose installed copy differs,
        // and a lost manifest is refused before the app quits (`staged_names`).
        Retired::ManifestRemoved => match fs::remove_dir_all(app_dir.join(STAGING_DIR)) {
            Err(e) if e.kind() != io::ErrorKind::NotFound => {
                crate::verr!("[UPDATER] Staging after {after} not deleted: {e}");
            }
            _ => {}
        },
        Retired::Nothing => {}
        Retired::Stuck(e) => {
            crate::verr!("[UPDATER] Staging after {after} still adoptable, not removed: {e}");
        }
    }
}

/// Deletes what earlier runs left in the install folder: trash, unfinished downloads, and a
/// staging that is no update. A download another instance still runs holds its mark, and keeps
/// its folder. Runs before CEF, like the recovery.
pub(crate) fn sweep_staging_trash() {
    if let Some(app_dir) = exe_dir() {
        sweep_trash_in(&app_dir);
    }
}

fn sweep_trash_in(app_dir: &Path) {
    let Ok(entries) = fs::read_dir(app_dir) else {
        return;
    };
    let mut untestable = Untestable::default();
    for entry in entries.flatten() {
        let Some(name) = entry.file_name().to_str().map(str::to_owned) else {
            continue;
        };
        // `file_type` does not follow a link: a link named like trash is not ours to follow.
        let Ok(kind) = entry.file_type() else {
            continue;
        };
        let swept = if kind.is_dir()
            && (name.starts_with(TRASH_PREFIX) || (name == STAGING_DIR && is_debris(app_dir)))
        {
            fs::remove_dir_all(entry.path())
        } else if kind.is_dir() && name.starts_with(ATTEMPT_PREFIX) {
            sweep_attempt(app_dir, &entry.path(), &name).map(|writer| {
                untestable.tally(writer);
            })
        } else if kind.is_file()
            && name.starts_with(ATTEMPT_PREFIX)
            && name
                .strip_suffix(LOCK_SUFFIX)
                .is_some_and(|folder| !app_dir.join(folder).exists())
        {
            // The mark of a download whose folder is gone: promoted, or deleted before a kill.
            remove_if_unheld(&entry.path()).map(|writer| {
                untestable.tally(writer);
            })
        } else {
            continue;
        };
        // Gone already is what was wanted: `read_dir` still lists a mark this very sweep deleted
        // with its folder, and another instance may have finished its own.
        if let Err(e) = swept
            && e.kind() != io::ErrorKind::NotFound
        {
            crate::verr!("[UPDATER] Leftover staging {name:?} not deleted: {e}");
        }
    }
    untestable.report(app_dir);
}

/// A staging whose manifest is gone, or whose version is not newer than this build's. The scan
/// adopts neither; one whose manifest cannot be read is kept.
fn is_debris(app_dir: &Path) -> bool {
    match fs::read(app_dir.join(STAGING_DIR).join(manifest_asset_name())) {
        Ok(bytes) => serde_json::from_slice::<Manifest>(&bytes)
            .is_ok_and(|staged| !is_newer(&staged.version, env!("CARGO_PKG_VERSION"))),
        Err(e) => e.kind() == io::ErrorKind::NotFound,
    }
}

/// Deletes an attempt folder whose download is over: one without its mark (made first, removed
/// last), or one whose mark this sweep can lock. A held mark, or one that cannot be tested,
/// keeps the folder.
fn sweep_attempt(app_dir: &Path, folder: &Path, name: &str) -> io::Result<Writer> {
    let lock_path = app_dir.join(format!("{name}{LOCK_SUFFIX}"));
    let held = match fs::File::options().read(true).write(true).open(&lock_path) {
        Ok(mark) => match Writer::from(mark.try_lock()) {
            Writer::Gone => Some(mark),
            kept => return Ok(kept),
        },
        Err(e) if e.kind() == io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    fs::remove_dir_all(folder)?;
    if held.is_some() {
        fs::remove_file(&lock_path)?;
    }
    Ok(Writer::Gone)
}

#[cfg(test)]
#[path = "../../tests/unit/updater/staging.rs"]
mod tests;
