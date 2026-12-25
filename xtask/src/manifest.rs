use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as BASE64;
use ed25519_dalek::{SigningKey, VerifyingKey};
pub(crate) use updater_contract::{FileEntry, Manifest};
use updater_contract::{MANIFEST_FILE, sha256_file};

use crate::read_workspace_version;

/// Minimum `SANDBOX_PROTOCOL_VERSION` the Linux .deb's system bootstrap must
/// have for in-app updates produced by this xtask to be safe to apply.
///
/// Bump this value when CEF's major version changes or libcef changes the
/// SUID-sandbox helper protocol. The corresponding
/// `/usr/lib/tidalunar/SANDBOX_PROTOCOL_VERSION` file is written from this
/// constant by the .deb packaging pipeline, and the in-app updater compares
/// the value here (read via the manifest field) against the system file.
pub(crate) const LINUX_SANDBOX_PROTOCOL_REQUIRED: u32 = 1;

/// The platform of the host that packages, macOS included: the published macOS manifests carry
/// this name, which `updater_contract::TARGET` calls unsupported.
fn target_triple() -> String {
    let os = if cfg!(target_os = "windows") {
        "windows"
    } else if cfg!(target_os = "macos") {
        "macos"
    } else {
        "linux"
    };

    let arch = if cfg!(target_arch = "x86_64") {
        "amd64"
    } else if cfg!(target_arch = "aarch64") {
        "arm64"
    } else {
        "unknown"
    };

    format!("{os}-{arch}")
}

fn file_entry(path: &Path) -> Result<FileEntry, String> {
    let size = fs::metadata(path)
        .map_err(|e| format!("cannot stat {}: {e}", path.display()))?
        .len();
    let sha256 = sha256_file(path).map_err(|e| format!("cannot hash {}: {e}", path.display()))?;
    Ok(FileEntry { sha256, size })
}

fn collect_files(
    dir: &Path,
    base: &Path,
    files: &mut BTreeMap<String, FileEntry>,
) -> Result<(), String> {
    let entries = fs::read_dir(dir).map_err(|e| format!("cannot read {}: {e}", dir.display()))?;

    for entry in entries {
        let path = entry
            .map_err(|e| format!("cannot read {}: {e}", dir.display()))?
            .path();
        let name = path
            .strip_prefix(base)
            .map_err(|e| format!("strip prefix: {e}"))?
            .to_string_lossy()
            .replace('\\', "/");

        if path.is_dir() {
            collect_files(&path, base, files)?;
        } else if name != MANIFEST_FILE && name != format!("{MANIFEST_FILE}.sig") {
            // The manifest cannot list its own hash; the updater writes it from the signed copy.
            files.insert(name, file_entry(&path)?);
        }
    }
    Ok(())
}

pub(crate) fn generate_manifest(bundle_dir: &Path) -> Result<(), String> {
    let version = read_workspace_version()?;

    // Upgrade floor: minimum installed version allowed to apply this update,
    // enforced in-app. "0.0.0" = no floor; keep it a concrete string (older
    // clients still parse the field).
    let min_version = "0.0.0".to_string();

    let target = target_triple();

    // Linux: declare the sandbox-helper protocol this payload requires. The
    // .deb launcher reads it from $USER_DIR/SANDBOX_PROTOCOL_REQUIRED to gate
    // against a stale system bootstrap. Written before collect_files: it
    // ships in the manifest, the update archives, and the payload tarball, and
    // is re-applied by in-app updates.
    if target.starts_with("linux-") {
        fs::write(
            bundle_dir.join("SANDBOX_PROTOCOL_REQUIRED"),
            format!("{LINUX_SANDBOX_PROTOCOL_REQUIRED}\n"),
        )
        .map_err(|e| format!("write SANDBOX_PROTOCOL_REQUIRED: {e}"))?;
    }

    let mut files = BTreeMap::new();
    collect_files(bundle_dir, bundle_dir, &mut files)?;

    let sandbox_protocol_required = if target.starts_with("linux-") {
        Some(LINUX_SANDBOX_PROTOCOL_REQUIRED)
    } else {
        None
    };
    let manifest = Manifest {
        version,
        min_version,
        target,
        files,
        sandbox_protocol_required,
        // CI stamps the real previous version into the published manifest.
        delta_from: None,
    };

    let json =
        serde_json::to_string_pretty(&manifest).map_err(|e| format!("serialize manifest: {e}"))?;
    fs::write(bundle_dir.join(MANIFEST_FILE), &json)
        .map_err(|e| format!("write {MANIFEST_FILE}: {e}"))?;

    println!("  Generated manifest.json ({} files)", manifest.files.len());
    Ok(())
}

pub(crate) fn generate_keypair() -> Result<(), String> {
    let mut secret = [0u8; 32];
    getrandom::fill(&mut secret).map_err(|e| format!("getrandom failed: {e}"))?;
    let signing_key = SigningKey::from_bytes(&secret);
    let verifying_key = VerifyingKey::from(&signing_key);

    let private_b64 = BASE64.encode(signing_key.to_bytes());
    let public_bytes = verifying_key.to_bytes();

    println!("=== Ed25519 Update Signing Keypair ===");
    println!();
    println!("PRIVATE KEY (store in GitHub Secret UPDATE_SIGNING_KEY):");
    println!("{private_b64}");
    println!();
    println!("PUBLIC KEY (replace the one in updater-contract/src/key.rs):");
    println!("pub const UPDATE_PUBLIC_KEY: [u8; 32] = {public_bytes:?};");
    println!();
    println!("PUBLIC KEY (base64):");
    println!("{}", BASE64.encode(public_bytes));

    Ok(())
}

/// Check a release manifest's `.sig` beside it against the key the builds embed. Run by CI after
/// signing: a secret that no longer matches the key fails the release instead of every client.
pub(crate) fn verify_manifest(args: &[String]) -> Result<(), String> {
    let [manifest] = args else {
        return Err("usage: verify-manifest <manifest.json>".to_string());
    };
    let manifest = Path::new(manifest);
    let sig_path = manifest.with_extension("json.sig");
    let bytes =
        fs::read(manifest).map_err(|e| format!("cannot read {}: {e}", manifest.display()))?;
    let sig = fs::read_to_string(&sig_path)
        .map_err(|e| format!("cannot read {}: {e}", sig_path.display()))?;
    updater_contract::verify_manifest(&bytes, &sig)
        .map_err(|e| format!("{}: {e}", manifest.display()))?;
    println!("{} verifies against the embedded key", manifest.display());
    Ok(())
}

#[cfg(test)]
#[path = "../tests/unit/manifest/manifest_emission_tests.rs"]
mod manifest_emission_tests;
