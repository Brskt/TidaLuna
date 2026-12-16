//! Manifest-diff cleanup: compute and delete files present in an old manifest
//! but absent from the new one, gated by the existing path-safety guard.

use std::fs;
use std::io::{self, Write};
use std::path::Path;

use anyhow::{Context, Result, bail};
use updater_contract::{Manifest, is_safe_relative_path};

/// [`Manifest::load`], its error naming the file.
pub(crate) fn load_manifest(path: &Path) -> Result<Option<Manifest>> {
    Manifest::load(path).with_context(|| format!("load {}", path.display()))
}

/// The installed manifest, for an apply that can do without it: absent or unusable, the apply
/// deletes no obsolete file and writes a new one.
pub(crate) fn read_installed(path: &Path) -> Option<Manifest> {
    load_manifest(path).unwrap_or_else(|e| {
        say!("[updater] Installed manifest unusable, no obsolete file removed: {e:#}");
        None
    })
}

/// Paths present in `old` but absent from `new`, filtered through
/// `is_safe_relative_path`; absolute / `..` / drive-prefix entries cannot
/// escape `app_dir`.
pub(crate) fn diff_removed(old: &Manifest, new: &Manifest, app_dir: &Path) -> Vec<String> {
    old.files
        .keys()
        .filter(|p| !new.files.contains_key(p.as_str()) && is_safe_relative_path(p, app_dir))
        .cloned()
        .collect()
}

/// Delete each path under `app_dir`. `NotFound` is benign (already gone) and
/// counted as a no-op success; every other `io::Error` is propagated for the
/// caller to decide whether to fail.
///
/// The installer's transactional retry of `manifest.old.json` depends on this
/// helper actually exiting non-zero when a file could not be removed (e.g.
/// AV-locked, ACL-denied) - silently swallowing those errors would let the
/// installer drop the only diff input on the next install attempt.
fn delete_paths(to_remove: &[String], app_dir: &Path) -> Result<usize> {
    let mut removed = 0usize;
    for rel in to_remove {
        let target = app_dir.join(rel);
        match fs::remove_file(&target) {
            Ok(()) => removed += 1,
            Err(e) if e.kind() == io::ErrorKind::NotFound => {}
            Err(e) => {
                return Err(e).with_context(|| format!("remove stale file {rel}"));
            }
        }
    }
    Ok(removed)
}

/// One-shot cleanup driver used by `--cleanup-stale`. Reads both manifests,
/// computes the diff, deletes. A missing old manifest is a first install (`Ok(0)`); an
/// unreadable one is an error, which makes the installer keep it for its retry.
pub(crate) fn cleanup_stale(
    app_dir: &Path,
    old_manifest: &Path,
    new_manifest: &Path,
) -> Result<usize> {
    if !app_dir.is_dir() {
        bail!("--app-dir not a directory: {}", app_dir.display());
    }
    let Some(old) = load_manifest(old_manifest)? else {
        return Ok(0);
    };
    let new = load_manifest(new_manifest)?
        .with_context(|| format!("--new-manifest not found: {}", new_manifest.display()))?;
    let removed = diff_removed(&old, &new, app_dir);
    delete_paths(&removed, app_dir)
}
