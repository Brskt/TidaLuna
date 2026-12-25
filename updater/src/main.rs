// Every line goes through say!, which a dead stderr cannot turn into a panic.
#![deny(clippy::print_stderr, clippy::print_stdout)]
#![deny(clippy::allow_attributes)]
use std::ffi::OsString;
use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, bail};
use updater_contract::journal::{
    self, Aside, Found, Journal, JournalFile, JournalState, Landed, Resolution,
};
use updater_contract::{
    MANIFEST_FILE, Manifest, STAGING_DIR, manifest_asset_name, same_path, sha256_file,
};

/// `eprintln!` without its panic. The app spawns the updater on its own stderr, and once that
/// pipe or terminal is gone (EPIPE, ENOSPC) `eprintln!` would panic mid-install. A line that
/// cannot be shown is dropped, as the app's own log does.
macro_rules! say {
    ($($arg:tt)*) => {{
        let _ = writeln!(std::io::stderr(), $($arg)*);
    }};
}

mod cleanup;
mod cli;
#[cfg(target_os = "windows")]
mod lock;
mod manifest;
mod platform;
mod process;

#[cfg(target_os = "linux")]
#[path = "../../src/updater/install_lock.rs"]
mod install_lock;

use cli::Request;
use manifest::{verify_delta_base, verify_manifest_signature};
#[cfg(target_os = "linux")]
use platform::enforce_sandbox_protocol_gate;
use process::{probe_exclusive_access, relaunch, show_error, wait_for_pid};

struct Args {
    pid: u32,
    version: String,
    app_dir: PathBuf,
    /// The app staged the update and always passes the flag: the helper downloads nothing, and a
    /// command line without it is refused.
    skip_download: bool,
}

/// The staged manifest once its signature checks out, with the exact bytes signed.
struct Verified {
    manifest: Manifest,
    bytes: Vec<u8>,
}

/// Where a step's new bytes come from.
enum Payload<'a> {
    /// The file of the same path in the staging folder.
    Staged,
    /// Bytes held in memory: the installed manifest, written from the signed copy.
    Signed(&'a [u8]),
}

struct Step<'a> {
    path: String,
    is_new: bool,
    payload: Payload<'a>,
}

struct Plan<'a> {
    steps: Vec<Step<'a>>,
    /// Files the installed manifest lists and the new one drops, and what an earlier apply still
    /// owes that this release does not ship: deleted once this apply commits.
    removed: Vec<String>,
    /// What an earlier apply still owes, unfiltered: owed again if this apply is undone.
    carried: Vec<String>,
}

impl Plan<'_> {
    /// Take on an earlier apply's debt, then drop from the deletions every path this release ships.
    /// Such a path is live once the apply commits; an undo puts the old release back, where it is
    /// not live, and `carried` keeps the full debt.
    fn owing(mut self, owed: Vec<String>, manifest: &Manifest) -> Self {
        for path in &owed {
            if !self.removed.iter().any(|r| same_path(r, path)) {
                self.removed.push(path.clone());
            }
        }
        let mut removed = std::mem::take(&mut self.removed);
        removed.retain(|path| !self.ships(path, manifest));
        self.removed = removed;
        self.carried = owed;
        self
    }

    fn ships(&self, path: &str, manifest: &Manifest) -> bool {
        manifest.ships(path) || self.steps.iter().any(|s| same_path(&s.path, path))
    }
}

fn main() {
    let argv: Vec<OsString> = std::env::args_os().skip(1).collect();
    match cli::parse(&argv) {
        Request::Nothing => {}
        // The installer runs this and already holds the install lock: no lock, dialog or relaunch.
        Request::CleanupStale(Ok(args)) => std::process::exit(cli::run_cleanup_stale(&args)),
        Request::CleanupStale(Err(e)) => {
            say!("[cleanup-stale] {e:#}");
            std::process::exit(2);
        }
        Request::Apply(parsed) => {
            if let Err(e) = parsed.and_then(run) {
                say!("Update failed: {e:#}");
                show_error(&format!("TidaLunar update failed:\n{e:#}"));
                // Relaunched even when the other arguments did not parse.
                if let Some(dir) = cli::app_dir_of(&argv) {
                    let _ = relaunch(&dir);
                }
                std::process::exit(1);
            }
        }
    }
}

fn run(args: Args) -> Result<()> {
    // Cross-process install/update mutex, in a namespace bounded by our SID; serialises
    // against an installer holding the same lock. RAII via Drop: released on
    // function return / process exit. Cleanup-mode bypasses this path entirely
    // (see fn main). Taken before the app's exit is awaited and dropped before the
    // relaunch: an app started in between reads it as an apply under way and leaves
    // the journal alone, and the relaunched one finds it free.
    #[cfg(target_os = "windows")]
    let install_lock = match lock::try_acquire()? {
        Some(lock) => lock,
        None => {
            show_error("Another TidaLunar installer is running. Update aborted.");
            bail!("install/update mutex held by another process");
        }
    };
    // A filesystem that takes no lock leaves the apply unmarked.
    #[cfg(target_os = "linux")]
    let install_lock = match install_lock::try_acquire_in(&args.app_dir) {
        Ok(Some(lock)) => Some(lock),
        Ok(None) => {
            show_error("Another TidaLunar update is running. Update aborted.");
            bail!("update lock held by another process");
        }
        Err(e) => {
            say!("[updater] Update lock unavailable ({e}); applying without it");
            None
        }
    };

    if !args.skip_download {
        bail!("no staged update to apply: check for updates again in TidaLunar");
    }

    say!("[updater] Waiting for PID {} to exit...", args.pid);
    wait_for_pid(args.pid)?;
    say!("[updater] PID {} exited", args.pid);

    say!("[updater] Checking file locks...");
    probe_exclusive_access(&args.app_dir)?;

    let owed = settle_earlier_journal(&args.app_dir)?;
    if !owed.is_empty() {
        say!("[updater] Carrying over: {}", owed.join(", "));
    }

    let staging_dir = args.app_dir.join(STAGING_DIR);
    let verified = verify_prestaged(&args, &staging_dir)?;
    let plan =
        plan_updates(&args.app_dir, &verified, &staging_dir)?.owing(owed, &verified.manifest);

    if plan.steps.is_empty() {
        say!("[updater] All files already up to date");
        remove_staging(&staging_dir);
        #[cfg(any(target_os = "windows", target_os = "linux"))]
        drop(install_lock);
        relaunch(&args.app_dir)?;
        return Ok(());
    }

    let names: Vec<&str> = plan.steps.iter().map(|s| s.path.as_str()).collect();
    say!(
        "[updater] {} files to update: {}",
        names.len(),
        names.join(", ")
    );
    if !plan.removed.is_empty() {
        say!(
            "[updater] {} files to remove: {}",
            plan.removed.len(),
            plan.removed.join(", ")
        );
    }

    let (committed, landed) = match commit_update(&args, &staging_dir, &plan) {
        Ok(done) => done,
        Err(e) => {
            // Under the lock still: an app started meanwhile must not resolve the same journal.
            undo_failed_apply(&args.app_dir, &staging_dir);
            return Err(e);
        }
    };

    say!("[updater] Cleaning up...");
    finish_committed(&args.app_dir, &committed, landed);
    remove_staging(&staging_dir);

    say!("[updater] Update complete, relaunching...");
    #[cfg(any(target_os = "windows", target_os = "linux"))]
    drop(install_lock);
    relaunch(&args.app_dir)?;

    Ok(())
}

/// Settle a journal an earlier apply left: kept for its leftovers, or written by the app after it
/// put the previous version back. Returns what it still owes, for this apply's journal to carry: a
/// new journal written over it would lose what it names.
fn settle_earlier_journal(app_dir: &Path) -> Result<Vec<String>> {
    match journal::read(app_dir) {
        Found::Absent => Ok(Vec::new()),
        Found::Torn => journal::discard(app_dir)
            .context("discard a torn update journal")
            .map(|()| Vec::new()),
        Found::Unreadable(e) => Err(e).context("read the update journal"),
        Found::Journal(earlier) => match earlier.resolve(app_dir) {
            Resolution::Done => Ok(close_resolved(app_dir, &earlier, &[])),
            Resolution::PutBack(asides) => Ok(close_resolved(app_dir, &earlier, &asides)),
            // The install is whole: what it still owes is only files to delete.
            Resolution::Leftovers(left) => Ok(left.into_iter().map(|u| u.path).collect()),
            Resolution::Inconsistent(left) => {
                bail!("an earlier update is not finished: {}", describe(&left))
            }
            Resolution::Unknown => bail!("an update journal from a newer TidaLunar is in the way"),
        },
    }
}

/// Close a journal `resolve` has just emptied or undone: delete it, or replace it with the debt it
/// leaves and finish that at once. Returns the paths still owed.
fn close_resolved(app_dir: &Path, resolved: &Journal, asides: &[Aside]) -> Vec<String> {
    let Some(debt) = resolved.debt_after_undo(asides) else {
        if let Err(e) = journal::discard(app_dir) {
            say!("[updater] Update journal not deleted: {e}");
        }
        return Vec::new();
    };
    match journal::write(app_dir, &debt) {
        Ok(landed) => finish_committed(app_dir, &debt, landed),
        Err(e) => {
            say!("[updater] What the undone update owes was not recorded: {e}");
            debt.deleted_files
        }
    }
}

/// Finish a committed journal just written, and return the paths still owed. When its name was not
/// flushed it is left for the app: a power cut may bring the pending journal back, and undoing
/// that one needs the backups this one would delete.
fn finish_committed(app_dir: &Path, committed: &Journal, landed: Landed) -> Vec<String> {
    if let Landed::NameNotFlushed(e) = landed {
        say!("[updater] Update journal not flushed ({e}): left for the app to finish");
        return committed.deleted_files.clone();
    }
    match committed.resolve(app_dir) {
        Resolution::Done => {
            if let Err(e) = journal::discard(app_dir) {
                say!("[updater] Update journal not deleted: {e}");
            }
            Vec::new()
        }
        // The leftovers can include, on Windows, the helper's own replaced image: a running image
        // refuses deletion. The journal stays for the app to finish on its next start.
        Resolution::Leftovers(left) => {
            say!("[updater] Left for the app to finish: {}", describe(&left));
            left.into_iter().map(|u| u.path).collect()
        }
        // A committed journal only finishes.
        Resolution::PutBack(_) | Resolution::Inconsistent(_) | Resolution::Unknown => {
            committed.deleted_files.clone()
        }
    }
}

fn verify_prestaged(args: &Args, staging_dir: &Path) -> Result<Verified> {
    say!("[updater] Using pre-downloaded staging...");
    let manifest_name = manifest_asset_name();
    let sig_name = format!("{manifest_name}.sig");

    let bytes = fs::read(staging_dir.join(&manifest_name)).context("read staged manifest")?;
    let sig_b64 =
        fs::read_to_string(staging_dir.join(&sig_name)).context("read staged signature")?;

    verify_manifest_signature(&bytes, &sig_b64).inspect_err(|_| remove_staging(staging_dir))?;

    let manifest: Manifest = serde_json::from_slice(&bytes).context("parse staged manifest")?;
    manifest.verify_release(&args.version)?;
    manifest.verify_target()?;

    #[cfg(target_os = "linux")]
    enforce_sandbox_protocol_gate(&manifest)?;

    // Turns "unchanged" from an inference about versions into a verified claim: a delta omits
    // files, and this checks them on disk.
    if let Err(what) = verify_delta_base(&manifest, &args.app_dir, staging_dir) {
        bail!("{what}");
    }

    Ok(Verified { manifest, bytes })
}

fn plan_updates<'a>(
    app_dir: &Path,
    verified: &'a Verified,
    staging_dir: &Path,
) -> Result<Plan<'a>> {
    say!("[updater] Comparing files...");
    let manifest = &verified.manifest;
    let mut steps = Vec::new();

    for (rel_path, entry) in &manifest.files {
        // Written from the signed bytes below, never from a staged copy.
        if rel_path == MANIFEST_FILE {
            continue;
        }
        let local_path = app_dir.join(rel_path);
        let staged_path = staging_dir.join(rel_path);

        if !staged_path.exists() {
            // Absent from the archive is the release calling this file unchanged, a claim
            // `verify_delta_base` has already checked against this disk. The existing copy stands.
            continue;
        }

        let staged_hash =
            sha256_file(&staged_path).with_context(|| format!("hash staged {rel_path}"))?;
        if staged_hash != entry.sha256 {
            remove_staging(staging_dir);
            bail!(
                "staged file {rel_path} hash mismatch: expected {}, got {staged_hash}",
                entry.sha256
            );
        }

        let local_exists = local_path.exists();
        let needs_update = !local_exists
            || sha256_file(&local_path).with_context(|| format!("hash installed {rel_path}"))?
                != entry.sha256;

        if needs_update {
            steps.push(Step {
                path: rel_path.clone(),
                is_new: !local_exists,
                payload: Payload::Staged,
            });
        }
    }

    // The installed manifest is read once, before the apply replaces it. The files the new one
    // drops come from it; its replacement lets the next update diff against the build really there.
    let installed_path = app_dir.join(MANIFEST_FILE);
    let installed = cleanup::read_installed(&installed_path);
    let removed = installed
        .as_ref()
        .map(|old| cleanup::diff_removed(old, manifest, app_dir))
        .unwrap_or_default();
    if !installed
        .as_ref()
        .is_some_and(|old| old.same_release(manifest))
    {
        // Last: until it is in place, the manifest on disk still describes the files a rollback
        // would put back.
        steps.push(Step {
            path: MANIFEST_FILE.to_owned(),
            is_new: !installed_path.exists(),
            payload: Payload::Signed(&verified.bytes),
        });
    }

    Ok(Plan {
        steps,
        removed,
        carried: Vec::new(),
    })
}

/// Returns the committed journal and whether its name is durable (`Landed`).
fn commit_update(args: &Args, staging_dir: &Path, plan: &Plan) -> Result<(Journal, Landed)> {
    let app_dir = &args.app_dir;
    let pending = Journal {
        version: args.version.clone(),
        state: JournalState::Pending,
        files: plan
            .steps
            .iter()
            .map(|step| JournalFile {
                path: step.path.clone(),
                backup: format!("{}.bak", step.path),
                is_new: step.is_new,
            })
            .collect(),
        deleted_files: plan.removed.clone(),
        carried: plan.carried.clone(),
    };

    // A backup already under one of these names is no copy of this apply's: a rollback would
    // rename it over the current file and put an older build in place.
    for jf in &pending.files {
        match fs::remove_file(app_dir.join(&jf.backup)) {
            Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
                return Err(e).with_context(|| format!("remove stale backup {}", jf.backup));
            }
            _ => {}
        }
    }

    let landed = journal::write(app_dir, &pending).context("write the update journal")?;
    // Every rename below relies on the journal's name being flushed: a power cut that lost it
    // would leave those renames with no journal naming them.
    if let Some(e) = landed.flush_failed() {
        bail!("flush the update journal: {e}");
    }
    if let Landed::NameNotFlushed(e) = &landed {
        say!("[updater] Update journal written, its folder not flushed: {e}");
    }

    // Retire the staged manifest first: the moves below empty the staging, and the app takes a
    // staging holding that manifest for a whole update.
    match fs::remove_file(staging_dir.join(manifest_asset_name())) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            return Err(e).context("retire the staged manifest");
        }
        _ => {}
    }

    say!("[updater] Applying update...");
    for (step, jf) in plan.steps.iter().zip(&pending.files) {
        let original = app_dir.join(&jf.path);
        let backup = app_dir.join(&jf.backup);

        if let Some(parent) = original.parent() {
            fs::create_dir_all(parent)
                .with_context(|| format!("create the folder of {}", jf.path))?;
        }

        if original.exists() {
            fs::rename(&original, &backup)
                .with_context(|| format!("failed to backup {}", jf.path))?;
        }

        match step.payload {
            Payload::Staged => {
                let staged = staging_dir.join(&jf.path);
                if let Err(e) = fs::rename(&staged, &original) {
                    // The rename failed: copy instead, which works across devices.
                    fs::copy(&staged, &original)
                        .with_context(|| format!("failed to install {} (rename: {e})", jf.path))?;
                    fs::remove_file(&staged).ok();
                }
            }
            Payload::Signed(bytes) => write_synced(&original, bytes)
                .with_context(|| format!("failed to install {}", jf.path))?,
        }
    }

    // Before any obsolete file goes: a rollback cannot bring one back, a committed journal
    // finishes deleting them.
    let committed = pending.commit();
    let landed =
        journal::write(app_dir, &committed).context("mark the update journal committed")?;
    Ok((committed, landed))
}

fn write_synced(path: &Path, bytes: &[u8]) -> std::io::Result<()> {
    let mut file = fs::File::create(path)?;
    file.write_all(bytes)?;
    file.sync_all()
}

/// Roll back a failed apply, then drop its staging when the staged manifest is gone: the app adopts
/// a staging only by that manifest.
fn undo_failed_apply(app_dir: &Path, staging_dir: &Path) {
    roll_back(app_dir);
    if matches!(
        staging_dir.join(manifest_asset_name()).try_exists(),
        Ok(false)
    ) {
        remove_staging(staging_dir);
    }
}

/// Undo a failed apply from its pending journal; one never written left nothing to undo.
fn roll_back(app_dir: &Path) {
    let Found::Journal(pending) = journal::read(app_dir) else {
        return;
    };
    if pending.state != JournalState::Pending {
        return;
    }
    say!("[updater] Rolling back...");
    match pending.resolve(app_dir) {
        Resolution::Done => {
            close_resolved(app_dir, &pending, &[]);
        }
        Resolution::PutBack(asides) => {
            let moved: Vec<String> = asides
                .iter()
                .map(|a| format!("{} -> {}", a.path, a.name))
                .collect();
            say!("[updater] Held files set aside: {}", moved.join(", "));
            close_resolved(app_dir, &pending, &asides);
        }
        Resolution::Inconsistent(left) | Resolution::Leftovers(left) => say!(
            "[updater] Rollback incomplete, left for the app: {}",
            describe(&left)
        ),
        Resolution::Unknown => {}
    }
}

fn remove_staging(staging_dir: &Path) {
    match fs::remove_dir_all(staging_dir) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => {
            say!("[updater] Staging folder not deleted: {e}");
        }
        _ => {}
    }
}

fn describe(left: &[journal::Unresolved]) -> String {
    left.iter()
        .map(|u| format!("{} ({})", u.path, u.error))
        .collect::<Vec<_>>()
        .join(", ")
}

#[cfg(test)]
#[path = "../tests/unit/main/main_tests.rs"]
mod main_tests;
