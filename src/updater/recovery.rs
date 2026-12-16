use std::path::Path;

use updater_contract::JOURNAL_FILE;
use updater_contract::journal::{self, Found, Journal, Landed, Resolution, Unresolved};

use super::util::exe_dir;

/// Proof that the install folder holds no half-applied update; only [`recover_interrupted_update`]
/// makes one. The front folder, install guard and Bun probe demand it: the updater swaps
/// `frontend/frontend.json` ahead of the exe, and a front check run first would refuse the state
/// the rollback repairs. It does not cover libcef (loaded earlier by the OS loader: Windows
/// delay-load, Linux RUNPATH) nor the Linux chrome-sandbox check; CEF `initialize` follows the
/// recovery by position alone.
pub(crate) struct Recovered(());

/// Why this launch exits at boot instead of running on the install folder.
pub(crate) enum BootHold {
    /// The install lock is held by the installer, on its wizard pages: only the user ends it.
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux")),
        expect(dead_code, reason = "macOS has no installer to hold the lock")
    )]
    Installer,
    /// The install lock is held by the updater, which relaunches the app once done, or by a holder
    /// this build cannot name.
    #[cfg_attr(
        not(any(target_os = "windows", target_os = "linux")),
        expect(dead_code, reason = "macOS has no updater to hold the lock")
    )]
    Updater,
    /// An interrupted update could not be finished; the journal stays for the next launch. Windows
    /// names the folder, the installer and the .zip; elsewhere the notice names the journal and
    /// the way out of the [`Stuck`] cause.
    Unresolved(Stuck),
    /// An interrupted update was undone, but the new images this process maps were set aside; the
    /// previous ones are back in place and the next launch runs them.
    Restored,
}

/// Why an interrupted update could not be finished.
pub(crate) enum Stuck {
    /// Its journal could not be read; the OS error.
    Unreadable(String),
    /// Its journal comes from a newer build.
    Unknown,
    /// The rollback stopped short; the text names the first file not put back and its error.
    Inconsistent(String),
}

impl Stuck {
    fn what(&self) -> String {
        match self {
            Self::Unreadable(e) => format!("its journal could not be read ({e})"),
            Self::Unknown => "its journal comes from a newer TidaLunar".to_owned(),
            Self::Inconsistent(what) => what.clone(),
        }
    }
}

/// Windows has two copies to repair, the installed one and the .zip. The installer never writes to
/// the .zip's folder, and one text names both ways out. Elsewhere each cause has its own.
fn unresolved_sentence(cause: &Stuck, windows: bool, folder: &str) -> String {
    let what = cause.what();
    if windows {
        let first = match cause {
            Stuck::Unreadable(_) | Stuck::Inconsistent(_) => {
                "Start it again: a program holding a file may have let go. If this message comes \
                 back, "
            }
            Stuck::Unknown => "To fix it, ",
        };
        return format!(
            "An interrupted update could not be finished: {what}. TidaLunar in {folder} did not \
             start. {first}download the latest installer and run it, choosing Yes when it offers \
             to discard the pending update; for a .zip copy, extract the latest .zip into a new \
             folder instead. Then start TidaLunar again."
        );
    }
    let way_out = match cause {
        Stuck::Unreadable(_) => "Make the journal readable, or remove it to give the update up: \
             files it had already replaced stay replaced."
            .to_owned(),
        Stuck::Unknown => "Start that newer version, or delete the journal to give the update up: \
             files it had already replaced stay replaced, which can leave two versions mixed."
            .to_owned(),
        Stuck::Inconsistent(_) => format!(
            "The install mixes two versions: extract a fresh TidaLunar into a new folder. For the \
             .deb, delete the journal and the file tidalunar in {folder} instead, then start \
             TidaLunar again to unpack the package's copy over it."
        ),
    };
    format!(
        "An interrupted update could not be finished: {what}. The journal, {JOURNAL_FILE}, is kept \
         in {folder} and tried again at each start. {way_out}"
    )
}

impl BootHold {
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    fn from_marker(installer_open: bool) -> Self {
        if installer_open {
            Self::Installer
        } else {
            Self::Updater
        }
    }

    /// For the log: why this launch exits.
    pub(crate) fn why(&self) -> &'static str {
        match self {
            Self::Installer | Self::Updater => "The install lock is held",
            Self::Unresolved(_) => "An interrupted update could not be finished",
            Self::Restored => "An interrupted update was undone",
        }
    }

    /// What the user is told, given whether the link this launch carried was kept. The updater
    /// relaunches the app by itself and needs no word.
    pub(crate) fn notice(&self, link_kept: bool) -> Option<String> {
        let link = if link_kept {
            " The link you opened will open then."
        } else {
            ""
        };
        match self {
            Self::Updater => None,
            Self::Installer => Some(format!(
                "The TidaLunar installer is open. Finish or close it, then start TidaLunar again.{link}"
            )),
            Self::Unresolved(cause) => {
                let folder = exe_dir().map_or_else(
                    || "the install folder".to_owned(),
                    |dir| dir.display().to_string(),
                );
                Some(format!(
                    "{}{link}",
                    unresolved_sentence(cause, cfg!(windows), &folder)
                ))
            }
            Self::Restored => Some(format!(
                "An interrupted update was undone and the previous version is back. Start \
                 TidaLunar again.{link}"
            )),
        }
    }
}

/// Check for and resolve any interrupted update journal, under the install lock: a journal found
/// with the lock free is a dead updater's. Must be called early in main(), before CEF init.
pub(crate) fn recover_interrupted_update() -> Result<Recovered, BootHold> {
    if let Some(app_dir) = exe_dir() {
        recover_at(&app_dir)?;
    }
    Ok(Recovered(()))
}

fn recover_at(app_dir: &Path) -> Result<(), BootHold> {
    let _held = hold_install(app_dir)?;
    recover_in(app_dir)
}

/// The install lock, held through the recovery; `None` where none can be taken. A managed install
/// has none.
#[cfg(any(target_os = "windows", target_os = "linux"))]
fn hold_install(app_dir: &Path) -> Result<Option<super::install_lock::InstallLock>, BootHold> {
    if crate::util::is_managed_install() {
        return Ok(None);
    }
    #[cfg(target_os = "windows")]
    let taken = {
        let _ = app_dir;
        super::install_lock::try_acquire()
    };
    #[cfg(target_os = "linux")]
    let taken = super::install_lock::try_acquire_in(app_dir);
    match taken {
        Ok(Some(lock)) => Ok(Some(lock)),
        Ok(None) => {
            // Read with the lock's namespace let go, which this process could not open twice.
            #[cfg(target_os = "windows")]
            let installer_open = super::install_wizard::is_open();
            // Only the updater takes the folder lock here; no installer runs on Linux.
            #[cfg(target_os = "linux")]
            let installer_open = false;
            Err(BootHold::from_marker(installer_open))
        }
        Err(e) => {
            crate::verr!("[UPDATER] Install lock unavailable, recovering without it: {e}");
            Ok(None)
        }
    }
}

/// macOS has no updater: nothing to wait out.
#[cfg(not(any(target_os = "windows", target_os = "linux")))]
fn hold_install(_app_dir: &Path) -> Result<Option<()>, BootHold> {
    Ok(None)
}

/// Settle the update journal in `app_dir`, if any, then delete the images earlier rollbacks set
/// aside. The sweep runs without a journal: an installer may have dropped the one naming them.
fn recover_in(app_dir: &Path) -> Result<(), BootHold> {
    settle_journal(app_dir)?;
    let failed = journal::sweep_asides(app_dir);
    if !failed.is_empty() {
        crate::verr!(
            "[UPDATER] Set-aside files not deleted, retried next launch: {}",
            describe(&failed)
        );
    }
    Ok(())
}

fn settle_journal(app_dir: &Path) -> Result<(), BootHold> {
    match journal::read(app_dir) {
        Found::Absent => Ok(()),
        // Kept: it may name files to put back. A passing cause (an antivirus) clears at a later
        // launch; one that stays is left to the way out the notice gives.
        Found::Unreadable(e) => {
            crate::verr!("[UPDATER] Update journal unreadable, kept: {e}");
            Err(BootHold::Unresolved(Stuck::Unreadable(e.to_string())))
        }
        Found::Torn => {
            crate::verr!("[UPDATER] Torn update journal deleted: it names nothing to undo");
            discard_settled(app_dir);
            Ok(())
        }
        Found::Journal(found) => settle(app_dir, &found),
    }
}

fn settle(app_dir: &Path, found: &Journal) -> Result<(), BootHold> {
    crate::vprintln!(
        "[UPDATER] Recovering the {:?} update to v{}",
        found.state,
        found.version
    );
    match found.resolve(app_dir) {
        Resolution::Done => match found.debt_after_undo(&[]) {
            None => {
                discard_settled(app_dir);
                crate::vprintln!("[UPDATER] Recovery complete");
                Ok(())
            }
            // An undone apply still owes the debt it carried; it is paid now, or at a later launch.
            Some(debt) => {
                if record_debt(app_dir, &debt) {
                    settle(app_dir, &debt)
                } else {
                    Ok(())
                }
            }
        },
        // This process still maps the images just set aside and exits; the next launch runs the
        // files put back and deletes the asides.
        Resolution::PutBack(asides) => {
            let moved: Vec<String> = asides
                .iter()
                .map(|a| format!("{} -> {}", a.path, a.name))
                .collect();
            crate::verr!(
                "[UPDATER] Interrupted update undone around held files; restarting: {}",
                moved.join(", ")
            );
            // Durable or not, the next launch finishes the debt: the images are still held now.
            if let Some(debt) = found.debt_after_undo(&asides) {
                record_debt(app_dir, &debt);
            }
            Err(BootHold::Restored)
        }
        // The install is whole: the journal stays for a later launch to delete what is left.
        Resolution::Leftovers(left) => {
            crate::verr!(
                "[UPDATER] Files of a finished update not deleted yet: {}",
                describe(&left)
            );
            Ok(())
        }
        Resolution::Inconsistent(left) => Err(unrestorable(&left)),
        Resolution::Unknown => {
            crate::verr!(
                "[UPDATER] Journal of the update to v{} written by a newer TidaLunar, kept",
                found.version
            );
            Err(BootHold::Unresolved(Stuck::Unknown))
        }
    }
}

/// Replace the undone journal with one naming what it still owes. True once that journal is
/// durably on disk: only then may the files it names be deleted.
fn record_debt(app_dir: &Path, debt: &Journal) -> bool {
    match journal::write(app_dir, debt) {
        Ok(Landed::Durable) => true,
        Ok(landed) => {
            if let Some(e) = landed.flush_failed() {
                crate::verr!("[UPDATER] Debt of an undone update not flushed, finished later: {e}");
            }
            false
        }
        // The pending journal stays and resolves again at the next launch.
        Err(e) => {
            crate::verr!("[UPDATER] Debt of an undone update not recorded: {e}");
            false
        }
    }
}

/// The rollback stopped short of `left`: the launch is refused, the journal kept.
fn unrestorable(left: &[Unresolved]) -> BootHold {
    crate::verr!(
        "[UPDATER] Interrupted update not undone, journal kept: {}",
        describe(left)
    );
    let what = left.first().map_or_else(
        || "a file could not be put back".to_owned(),
        |u| format!("{} could not be put back ({})", u.path, u.error),
    );
    BootHold::Unresolved(Stuck::Inconsistent(what))
}

/// Delete the settled journal. The staging is not its to delete: a later download may own it, and
/// the launch sweep removes one that is no update.
fn discard_settled(app_dir: &Path) {
    if let Err(e) = journal::discard(app_dir) {
        crate::verr!("[UPDATER] Settled update journal not deleted: {e}");
    }
}

fn describe(left: &[Unresolved]) -> String {
    left.iter()
        .map(|u| format!("{} ({})", u.path, u.error))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "../../tests/unit/updater/recovery.rs"]
mod tests;
