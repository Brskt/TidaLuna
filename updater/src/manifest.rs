use std::io::{ErrorKind, Write};
use std::path::Path;

use anyhow::{Context, Result};
use updater_contract::{Manifest, sha256_file};

use crate::remove_staging;

/// Verify an Ed25519 signature over manifest bytes.
pub(crate) fn verify_manifest_signature(manifest_bytes: &[u8], sig_b64: &str) -> Result<()> {
    updater_contract::verify_manifest(manifest_bytes, sig_b64).context("update rejected")?;
    say!("[updater] Manifest signature verified");
    Ok(())
}

/// Check the files a delta archive omitted against the hashes the signed manifest records.
///
/// "Unchanged" is settled at release-build time by two manifests agreeing on a hash, which
/// says nothing about the bytes on this machine. Reports the first disagreement.
pub(crate) fn verify_delta_base(
    manifest: &Manifest,
    app_dir: &Path,
    staging_dir: &Path,
) -> Result<(), String> {
    for (rel_path, entry) in &manifest.files {
        // `exists()` reads a failed `stat` as absent: the check below would discard a good staging.
        match staging_dir.join(rel_path).try_exists() {
            Ok(true) => continue,
            Ok(false) => {}
            Err(e) => return Err(format!("{rel_path}: cannot check the staged file: {e}")),
        }
        match sha256_file(&app_dir.join(rel_path)) {
            Ok(hash) if hash == entry.sha256 => {}
            Ok(hash) => {
                remove_staging(staging_dir);
                return Err(format!(
                    "{rel_path} is absent from the archive and the local copy does not match \
                     the manifest: expected {}, found {hash}",
                    entry.sha256
                ));
            }
            Err(e) => {
                // Only on proof: a failed read says nothing about the content.
                if e.kind() == ErrorKind::NotFound {
                    remove_staging(staging_dir);
                }
                return Err(format!(
                    "{rel_path} is absent from the archive and unreadable locally: {e}"
                ));
            }
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/manifest/manifest_tests.rs"]
mod manifest_tests;
