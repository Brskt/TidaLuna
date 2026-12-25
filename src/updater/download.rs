use std::fs;
use std::io::Write;
use std::path::Path;

use anyhow::{Context, bail};
use futures_util::StreamExt;
use tokio_util::sync::CancellationToken;
use updater_contract::{manifest_asset_name, sha256_file};

use super::extract::{ExpectedFiles, extract_archive};
use super::staging::{Attempt, Promotion};
use super::types::{GhAsset, Manifest, UPDATER_STATE};
use super::util::{MAX_MANIFEST_BYTES, exe_dir, fetch_capped};
use crate::util::byte_cap::bump_capped;

fn check_cancel(cancel: &CancellationToken) -> anyhow::Result<()> {
    if cancel.is_cancelled() {
        bail!("cancelled");
    }
    Ok(())
}

/// What the user reads for a failed download: a full disk, theirs to fix, is named.
fn user_message(e: &anyhow::Error) -> String {
    use std::io::ErrorKind::{QuotaExceeded, StorageFull};
    let disk_full = e.chain().any(|cause| {
        cause
            .downcast_ref::<std::io::Error>()
            .is_some_and(|io| matches!(io.kind(), StorageFull | QuotaExceeded))
    });
    if disk_full {
        "Not enough disk space for the update".to_string()
    } else {
        e.to_string()
    }
}

/// Tries at promoting a finished download, a pause apart: on Windows a file of the fresh tree
/// held open refuses the folder's rename for a while. Velopack retries its own folder renames
/// at 1 s intervals.
const PROMOTE_TRIES: u32 = 10;
const PROMOTE_PAUSE: std::time::Duration = std::time::Duration::from_secs(1);

pub(super) async fn download_update(
    version: String,
    assets: Vec<GhAsset>,
    cancel: CancellationToken,
) {
    // A download that fails takes its folder with it: the attempt's last owner deletes it.
    let attempt = match download_update_inner(&version, &assets, &cancel).await {
        Ok(attempt) => attempt,
        Err(e) => {
            // A redirect refusal names the url it came from, which can be signed.
            let chain = crate::util::redact_urls_in(&format!("{e:#}"));
            let mut state = UPDATER_STATE.lock().await;
            if state.fail_download(&cancel) {
                crate::verr!("[UPDATER] Download failed for v{version}: {chain}");
                // Handed over unescaped: `emit_ipc_event_with_args` encodes every argument, and
                // a caller that escapes first is escaping what the encoder then escapes again.
                crate::app_state::emit_ipc_event_with_args("updater.error", &[&user_message(&e)]);
            } else {
                // Cancelled, dismissed, or replaced by a later download that keeps the phase.
                crate::vprintln!("[UPDATER] Download of v{version} superseded: {chain}");
            }
            return;
        }
    };

    let mut promotion = Promotion::default();
    let mut tries = 0;
    // The lock is released between tries. An end that lands meanwhile aborts the task at its
    // next await; dropping the attempt then deletes its folder, and dropping the promotion
    // deletes what its tries moved to the trash.
    let promoted = loop {
        tries += 1;
        let mut state = UPDATER_STATE.lock().await;
        if !state.owns(&cancel) {
            // An end the abort missed: it only lands at an await. Announcing now would offer a
            // version the state has already dropped.
            crate::vprintln!("[UPDATER] v{version} is no longer wanted; dropping its staging");
            break false;
        }
        match promotion.try_once(&attempt) {
            Ok(()) => {
                state.finish_download(&cancel);
                crate::vprintln!("[UPDATER] Pre-download complete for v{version}");
                crate::app_state::emit_ipc_event_with_args("updater.ready", &[&version]);
                break true;
            }
            // `NotFound` means the attempt is gone, and no pause brings it back. A folder held
            // open yields `PermissionDenied` or a sharing violation without a specific kind; both
            // are retried.
            Err(e) if e.kind() != std::io::ErrorKind::NotFound && tries < PROMOTE_TRIES => {
                drop(state);
                tokio::time::sleep(PROMOTE_PAUSE).await;
            }
            Err(e) => {
                crate::verr!("[UPDATER] v{version} was downloaded but could not be staged: {e}");
                state.fail_download(&cancel);
                crate::app_state::emit_ipc_event_with_args(
                    "updater.error",
                    &[&format!("The update could not be staged: {e}")],
                );
                break false;
            }
        }
    };
    drop(attempt);
    if let Err(e) =
        tokio::task::spawn_blocking(move || promotion.finish(promoted, "a promotion")).await
    {
        crate::verr!("[UPDATER] Staging cleanup after a promotion failed: {e}");
    }
}

/// The manifest of the release offered as `version`, admitted only once its signature checks out,
/// it names that very version, and it was built for this platform. Nothing reads its fields before.
fn admit_manifest(bytes: &[u8], sig: &[u8], version: &str) -> anyhow::Result<Manifest> {
    super::verify::verify_manifest_signature(bytes, sig).context("manifest signature invalid")?;
    let manifest: Manifest = serde_json::from_slice(bytes).context("invalid manifest JSON")?;
    manifest.verify_release(version)?;
    manifest.verify_target()?;
    Ok(manifest)
}

async fn download_update_inner(
    version: &str,
    assets: &[GhAsset],
    cancel: &CancellationToken,
) -> anyhow::Result<Attempt> {
    let app_dir = exe_dir().context("cannot resolve exe dir")?;
    let client = &*crate::state::CORE_CLIENT;
    check_cancel(cancel)?;

    let (manifest_bytes, sig_bytes) = download_manifest_and_sig(client, assets).await?;
    let manifest = admit_manifest(&manifest_bytes, &sig_bytes, version)?;
    #[cfg(target_os = "linux")]
    super::util::enforce_sandbox_protocol_gate(&manifest)?;

    // Skip-migration floor; the signature is verified above and min_version is trusted.
    let current = env!("CARGO_PKG_VERSION");
    if !super::util::meets_min_version(current, &manifest.min_version) {
        anyhow::bail!(
            "update v{} requires installed version >= v{}, but have v{}",
            manifest.version,
            manifest.min_version,
            current
        );
    }
    // Anti-rollback: reject any target not newer than the high-water mark.
    let mark = super::highwater::load(&crate::state::cache_data_dir());
    if !super::util::is_newer(&manifest.version, &mark) {
        anyhow::bail!(
            "update v{} is not newer than the highest installed version v{} (anti-rollback)",
            manifest.version,
            mark
        );
    }
    check_cancel(cancel)?;

    // A delta omits every file whose hash CI found unchanged between the two releases, a
    // claim about the releases and not about this disk. Verification below can therefore
    // reject the local base, in which case the same update retries against the full archive;
    // failing hard would let one damaged file block every future update from inside the app.
    let mut use_delta = manifest.delta_from.as_deref() == Some(current);
    let attempt = loop {
        // One folder per iteration: the delta's folder is dropped on a base mismatch, and deleted
        // by its last owner.
        let attempt = Attempt::create(&app_dir)?;
        let staging = attempt.path().to_path_buf();

        let (archive_name, archive_asset) = {
            let delta_name = super::delta_archive_name(version);
            let delta = if use_delta {
                assets.iter().find(|a| a.name == delta_name)
            } else {
                None
            };
            match delta {
                Some(a) => {
                    crate::vprintln!("[UPDATER] Using delta from v{current}");
                    (delta_name, a)
                }
                None => {
                    use_delta = false;
                    let full = super::archive_name(version);
                    let a = assets
                        .iter()
                        .find(|x| x.name == full)
                        .with_context(|| format!("release missing {full}"))?;
                    (full, a)
                }
            }
        };

        let archive_path = staging.join(&archive_name);
        stream_to_file(
            client,
            &archive_asset.browser_download_url,
            &archive_path,
            &attempt,
            cancel,
        )
        .await?;
        check_cancel(cancel)?;

        crate::vprintln!("[UPDATER] Extracting...");
        {
            let archive = archive_path.clone();
            let expected = ExpectedFiles::of(&manifest);
            // The extraction holds its own handle: an abort cannot stop it, and the folder must
            // outlive it.
            let attempt = attempt.clone();
            tokio::task::spawn_blocking(move || {
                extract_archive(&archive, attempt.path(), expected)
            })
            .await
            .context("extract task panicked")??;
        }
        fs::remove_file(&archive_path).ok();
        check_cancel(cancel)?;

        // Off the runtime, like `extract_archive` above: verifying a delta hashes every file
        // the archive did not ship, which is most of what CEF installs, and would stall every
        // other task on the runtime, playback segment fetches included. `spawn_blocking`
        // rather than `block_in_place` because work behind the latter cannot be cancelled and
        // this path is built around a `CancellationToken`. Owned arguments because
        // `spawn_blocking` demands `'static`, which is also why the list below is rebuilt per
        // iteration rather than hoisted; ownership can only be handed over once, and the loop
        // runs twice at most, on a delta-base mismatch.
        let expected: Vec<(String, String)> = manifest
            .files
            .iter()
            .map(|(path, entry)| (path.clone(), entry.sha256.clone()))
            .collect();
        let verify = {
            let attempt = attempt.clone();
            let app_dir = app_dir.clone();
            tokio::task::spawn_blocking(move || {
                verify_staged_files(&expected, attempt.path(), &app_dir, use_delta)
            })
            .await
            .context("verify task panicked")?
        };
        match verify {
            Ok(()) => break attempt,
            // Only reachable while `use_delta` is true, and the retry clears it; this
            // falls back exactly once.
            Err(StagingError::DeltaBaseMismatch(what)) => {
                crate::verr!(
                    "[UPDATER] Local base does not match the delta's assumption ({what}); \
                     re-downloading the full archive"
                );
                use_delta = false;
            }
            Err(StagingError::Fatal(e)) => return Err(e),
        }
    };

    let manifest_name = manifest_asset_name();
    let sig_name = format!("{manifest_name}.sig");
    // Written last: it acts as the completion marker for --skip-download.
    let staging = attempt.path();
    fs::write(staging.join(&manifest_name), &manifest_bytes).context("write staged manifest")?;
    fs::write(staging.join(&sig_name), &sig_bytes).context("write staged signature")?;

    crate::vprintln!("[UPDATER] Staging complete for v{version}");
    Ok(attempt)
}

/// The manifest and its detached signature, as fetched: parsed only once the signature checks out.
async fn download_manifest_and_sig(
    client: &reqwest::Client,
    assets: &[GhAsset],
) -> anyhow::Result<(Vec<u8>, Vec<u8>)> {
    let manifest_name = manifest_asset_name();
    let sig_name = format!("{manifest_name}.sig");

    let manifest_asset = assets
        .iter()
        .find(|a| a.name == manifest_name)
        .with_context(|| format!("release missing {manifest_name}"))?;
    let sig_asset = assets
        .iter()
        .find(|a| a.name == sig_name)
        .with_context(|| format!("release missing {sig_name}"))?;

    crate::vprintln!("[UPDATER] Downloading manifest + signature...");
    tokio::try_join!(
        fetch_capped(
            client,
            &manifest_asset.browser_download_url,
            MAX_MANIFEST_BYTES,
            "manifest",
        ),
        fetch_capped(
            client,
            &sig_asset.browser_download_url,
            MAX_MANIFEST_BYTES,
            "signature",
        ),
    )
}

/// Hard ceiling on the archive download. Far above any real release; bounds disk if an
/// oversized body is streamed before the staged-file hash check can reject it.
const MAX_ARCHIVE_BYTES: u64 = 2 * 1024 * 1024 * 1024;

/// How long the archive's server may send nothing. Timed around each wait on the network only:
/// a client `read_timeout` would also count a slow disk write between two reads as silence.
const ARCHIVE_SILENCE: std::time::Duration = std::time::Duration::from_secs(30);

/// Archive bytes gathered before one write: each write runs on a blocking thread, where a slow disk
/// or an antivirus scan holds no worker the playback fetches share.
const ARCHIVE_FLUSH_BYTES: usize = 1024 * 1024;

/// The archive file and the attempt folder it sits in, moved onto a blocking thread for each write.
struct ArchiveFile {
    // Declared first, dropped first: closed before the attempt's last owner deletes its folder.
    file: fs::File,
    _attempt: Attempt,
}

impl ArchiveFile {
    /// Write `batch` off the async workers. An abort leaves the write running, its file and folder
    /// kept alive by the value it moved.
    async fn write(mut self, batch: Vec<u8>) -> anyhow::Result<Self> {
        tokio::task::spawn_blocking(move || self.file.write_all(&batch).map(|()| self))
            .await
            .context("archive write task panicked")?
            .context("write archive chunk")
    }
}

async fn stream_to_file(
    client: &reqwest::Client,
    url: &str,
    dest: &Path,
    attempt: &Attempt,
    cancel: &CancellationToken,
) -> anyhow::Result<()> {
    let name = dest
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("update");
    crate::vprintln!("[UPDATER] Downloading {name}...");

    // A timeout is returned as is, with no context over it: the user reads this message.
    let resp = tokio::time::timeout(ARCHIVE_SILENCE, client.get(url).send())
        .await
        .map_err(|_| anyhow::anyhow!("the server sent no answer"))?
        .context("download archive")?;

    if !resp.status().is_success() {
        bail!("archive download returned {}", resp.status());
    }

    let mut out = ArchiveFile {
        file: fs::File::create(dest).context("create archive file")?,
        _attempt: attempt.clone(),
    };
    let mut pending = Vec::with_capacity(ARCHIVE_FLUSH_BYTES);
    let mut stream = resp.bytes_stream();
    let mut total = 0u64;
    loop {
        let next = tokio::time::timeout(ARCHIVE_SILENCE, stream.next())
            .await
            .map_err(|_| anyhow::anyhow!("the server stopped sending"))?;
        let Some(chunk) = next else { break };
        check_cancel(cancel)?;
        let chunk = chunk.context("read archive chunk")?;
        total = bump_capped(total, chunk.len(), MAX_ARCHIVE_BYTES)?;
        pending.extend_from_slice(&chunk);
        if pending.len() >= ARCHIVE_FLUSH_BYTES {
            let batch = std::mem::replace(&mut pending, Vec::with_capacity(ARCHIVE_FLUSH_BYTES));
            out = out.write(batch).await?;
        }
    }
    // The last batch, and the close, off the workers too.
    let last = out.write(pending).await?;
    tokio::task::spawn_blocking(move || drop(last))
        .await
        .context("archive close task panicked")?;

    Ok(())
}

/// Why staging verification failed, split by what the caller can do about it.
enum StagingError {
    /// A file the delta omitted as "unchanged" is absent or does not match the manifest
    /// hash on disk. The downloaded bytes are fine; the assumed base is not: the full
    /// archive will succeed where this delta cannot.
    DeltaBaseMismatch(String),
    /// The bytes we just downloaded are wrong. Retrying the same thing cannot help.
    Fatal(anyhow::Error),
}

/// `expected` pairs each manifest path with the SHA-256 the signed manifest records for it.
/// Blocking and I/O-bound; call it through `spawn_blocking`.
fn verify_staged_files(
    expected: &[(String, String)],
    staging: &Path,
    app_dir: &Path,
    is_delta: bool,
) -> Result<(), StagingError> {
    crate::vprintln!("[UPDATER] Verifying staged files...");
    for (rel_path, expected_hash) in expected {
        let staged_path = staging.join(rel_path);
        if !staged_path.exists() {
            if !is_delta {
                return Err(StagingError::Fatal(anyhow::anyhow!(
                    "staged file missing from full archive: {rel_path}"
                )));
            }
            // The signature makes the expected hash trustworthy, but what it attests is the
            // hash table, never the state of this disk. A local file that differs (bit rot, an
            // incomplete rollback, tampering) fails the delta here, and the full archive is tried.
            let local_path = app_dir.join(rel_path);
            let local_hash = match sha256_file(&local_path) {
                Ok(h) => h,
                Err(e) => {
                    return Err(StagingError::DeltaBaseMismatch(format!("{rel_path}: {e}")));
                }
            };
            if local_hash != *expected_hash {
                return Err(StagingError::DeltaBaseMismatch(format!(
                    "{rel_path}: expected {expected_hash}, found {local_hash}"
                )));
            }
            continue;
        }
        let hash = sha256_file(&staged_path)
            .with_context(|| format!("hash staged file {rel_path}"))
            .map_err(StagingError::Fatal)?;
        if hash != *expected_hash {
            return Err(StagingError::Fatal(anyhow::anyhow!(
                "staged file {rel_path} hash mismatch: expected {expected_hash}, got {hash}"
            )));
        }
    }
    Ok(())
}
