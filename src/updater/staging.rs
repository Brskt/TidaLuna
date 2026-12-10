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

use super::util::exe_dir;

const STAGING_DIR: &str = ".update-staging";

/// What a retired staging is renamed to. A sweep on this prefix never matches the live
/// [`STAGING_DIR`], which is shorter than this prefix.
const TRASH_PREFIX: &str = ".update-staging.trash-";

/// Where a download works until it is promoted to [`STAGING_DIR`]. It needs its own name: an
/// extraction outlives its download, and under a shared name it would write into the next staging.
const ATTEMPT_PREFIX: &str = ".update-staging.attempt-";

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
        let path = app_dir.join(name);
        fs::create_dir(&path).context("create staging dir")?;
        Ok(Self(Arc::new(AttemptDir {
            app_dir: app_dir.to_path_buf(),
            path,
            slot: Some(slot),
        })))
    }

    pub(super) fn path(&self) -> &Path {
        &self.0.path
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
        let slot = self.slot.take();
        off_the_worker(move || {
            if let Err(e) = fs::remove_dir_all(&path)
                && e.kind() != io::ErrorKind::NotFound
            {
                crate::verr!("[UPDATER] Unfinished staging {path:?} not deleted: {e}");
            }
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
    /// retired by whatever stages next.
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
        Err(_) => match fs::remove_file(staging.join(super::manifest_name())) {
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
        // and a lost manifest makes the apply download again.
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

/// Deletes the trash and the unfinished downloads a previous run left in the install folder.
/// Runs before CEF, like the recovery.
pub(crate) fn sweep_staging_trash() {
    if let Some(app_dir) = exe_dir() {
        sweep_trash_in(&app_dir);
    }
}

fn sweep_trash_in(app_dir: &Path) {
    let Ok(entries) = fs::read_dir(app_dir) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        let is_trash = name
            .to_str()
            .is_some_and(|n| n.starts_with(TRASH_PREFIX) || n.starts_with(ATTEMPT_PREFIX));
        // `file_type` does not follow a link: a link named like trash is not ours to follow.
        if !is_trash || !entry.file_type().is_ok_and(|t| t.is_dir()) {
            continue;
        }
        if let Err(e) = fs::remove_dir_all(entry.path()) {
            crate::verr!("[UPDATER] Leftover staging {name:?} not deleted: {e}");
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/updater/staging.rs"]
mod tests;
