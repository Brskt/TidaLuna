use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::{Duration, Instant};

use updater_contract::{STAGING_DIR, manifest_asset_name};

use super::types::{GhRelease, Manifest};

/// The time limit for one short updater request, redirects and body included; long enough for the
/// release list over a slow link.
pub(super) const UPDATE_REQUEST_TIMEOUT: Duration = Duration::from_secs(60);

/// A GET bounded by [`UPDATE_REQUEST_TIMEOUT`], body included. Use it for short responses only;
/// the archive's `stream_to_file` bounds silence instead.
pub(super) fn update_get(client: &reqwest::Client, url: &str) -> reqwest::RequestBuilder {
    client.get(url).timeout(UPDATE_REQUEST_TIMEOUT)
}

/// Cap on the manifest and its detached signature: small first-party files, refused past this
/// before anything checks them.
pub(super) const MAX_MANIFEST_BYTES: usize = 16 * 1024 * 1024;

/// `url`'s whole body, refused past `max` bytes and on any status but success. A release asset
/// removed since the check answers 404: that status is the error, not a parse failure.
pub(super) async fn fetch_capped(
    client: &reqwest::Client,
    url: &str,
    max: usize,
    what: &str,
) -> anyhow::Result<Vec<u8>> {
    use anyhow::Context;

    let resp = update_get(client, url)
        .send()
        .await
        .with_context(|| format!("download {what}"))?;
    if !resp.status().is_success() {
        anyhow::bail!("{what} download returned {}", resp.status());
    }
    // Formatted, not wrapped: its cap would print twice in a full chain.
    crate::state::read_capped(resp, max)
        .await
        .map_err(|e| anyhow::anyhow!("{what}: {e}"))
}

/// The shortest pause after a refusal without `retry-after`. GitHub asks for a minute when it
/// names no wait.
const PAUSE_FLOOR: Duration = Duration::from_secs(60);
/// The longest pause: the quota's window is an hour, and a clock a day off must not stretch it.
const PAUSE_CEILING: Duration = Duration::from_secs(3600);

/// Until when GitHub said to stop asking. Kept for the process only: a restart asks once more,
/// and a refusal arms it again.
static PAUSED_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// An API request not sent because GitHub said to wait; it carries the time left and displays as
/// a message worded for the user.
#[derive(Debug)]
pub(super) struct Paused(pub(super) Duration);

impl std::fmt::Display for Paused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let minutes = self.0.as_secs().div_ceil(60).max(1);
        write!(
            f,
            "GitHub is limiting update checks; try again in about {minutes} min"
        )
    }
}

impl std::error::Error for Paused {}

/// How long a response tells the app to stop asking, after GitHub's rules: `retry-after` when
/// given, else the quota's reset when none is left, else a minute; never past an hour. Only a
/// refusal pauses: `x-ratelimit-remaining` may read 0 on one response and more on the next.
pub(super) fn pause_for(
    status: u16,
    retry_after: Option<u64>,
    remaining: Option<u64>,
    reset_epoch: Option<u64>,
    now_epoch: u64,
) -> Option<Duration> {
    if !matches!(status, 403 | 429) {
        return None;
    }
    let wait = match (retry_after, remaining, reset_epoch) {
        (Some(secs), _, _) => Duration::from_secs(secs),
        (None, Some(0), Some(reset)) => {
            Duration::from_secs(reset.saturating_sub(now_epoch)).max(PAUSE_FLOOR)
        }
        _ => PAUSE_FLOOR,
    };
    Some(wait.min(PAUSE_CEILING))
}

fn paused_now() -> Option<Duration> {
    let until = *PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    until
        .and_then(|until| until.checked_duration_since(Instant::now()))
        .filter(|left| !left.is_zero())
}

/// A longer pause already running is kept, not shortened.
fn pause(wait: Duration) {
    let until = Instant::now() + wait;
    let mut paused = PAUSED_UNTIL.lock().unwrap_or_else(|e| e.into_inner());
    *paused = Some(paused.map_or(until, |held| held.max(until)));
}

fn header_u64(resp: &reqwest::Response, name: &str) -> Option<u64> {
    resp.headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.trim().parse().ok())
}

async fn fetch_gh_json<T: serde::de::DeserializeOwned>(
    client: &reqwest::Client,
    endpoint: &str,
) -> Result<T, anyhow::Error> {
    use anyhow::Context;

    if let Some(left) = paused_now() {
        return Err(Paused(left).into());
    }

    let current_version = env!("CARGO_PKG_VERSION");
    let url = format!(
        "https://api.github.com/repos/{}/{}/{}",
        super::GITHUB_OWNER,
        super::GITHUB_REPO,
        endpoint
    );

    let resp = update_get(client, &url)
        .header("Accept", "application/vnd.github+json")
        .header("User-Agent", format!("TidaLunar/{current_version}"))
        .send()
        .await
        .context("fetch release")?;

    if !resp.status().is_success() {
        let now_epoch = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| since.as_secs());
        if let Some(wait) = pause_for(
            resp.status().as_u16(),
            header_u64(&resp, reqwest::header::RETRY_AFTER.as_str()),
            header_u64(&resp, "x-ratelimit-remaining"),
            header_u64(&resp, "x-ratelimit-reset"),
            now_epoch,
        ) {
            crate::vprintln!("[UPDATER] GitHub returned {}; pausing", resp.status());
            pause(wait);
            return Err(Paused(wait).into());
        }
        anyhow::bail!("GitHub API returned {}", resp.status());
    }

    let body = resp.text().await.context("read release body")?;
    serde_json::from_str(&body).context("parse release")
}

/// The repo's release list, newest first (one page; the fork's whole history
/// fits well under the 100-item cap).
pub(super) async fn fetch_gh_releases(
    client: &reqwest::Client,
) -> Result<Vec<GhRelease>, anyhow::Error> {
    fetch_gh_json(client, "releases?per_page=100").await
}

/// Returns the staged version if a valid pre-downloaded update exists.
pub(super) fn detect_staged_update() -> Option<String> {
    let app_dir = exe_dir()?;
    let manifest_path = app_dir.join(STAGING_DIR).join(manifest_asset_name());
    let data = fs::read(&manifest_path).ok()?;
    let manifest: Manifest = serde_json::from_slice(&data).ok()?;
    if manifest.verify_target().is_err() {
        return None;
    }
    #[cfg(target_os = "linux")]
    if check_sandbox_protocol(&manifest, read_system_sandbox_protocol()).is_err() {
        // Staged update is incompatible with the current system bootstrap.
        // Don't surface it; the user must run apt upgrade first.
        return None;
    }
    let current = env!("CARGO_PKG_VERSION");
    if is_newer(&manifest.version, current) {
        Some(manifest.version)
    } else {
        None
    }
}

/// Reject absolute paths and directory-escape components.
pub(super) fn is_safe_relative_path(rel: &str, base: &Path) -> bool {
    let p = Path::new(rel);
    if p.is_absolute() {
        return false;
    }
    for c in p.components() {
        if matches!(
            c,
            std::path::Component::ParentDir | std::path::Component::Prefix(_)
        ) {
            return false;
        }
    }
    base.join(rel).starts_with(base)
}

pub(super) fn exe_dir() -> Option<PathBuf> {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
}

/// Ordering key for release versions with CI dev builds in the mix: SemVer
/// ranks `X.Y.Z-alpha.dev.5` ABOVE `X.Y.Z-alpha` (a longer prerelease list
/// wins on a shared prefix), but a promoted release must outrank the dev
/// builds it was cut from.
pub(super) fn dev_order_key(v: &str) -> Option<(semver::Version, bool, u64)> {
    let parsed = semver::Version::parse(v).ok()?;
    let ids: Vec<&str> = parsed.pre.split('.').collect();
    let dev_n = match ids.as_slice() {
        [.., "dev", n] => n.parse::<u64>().ok(),
        _ => None,
    };
    let mut base = parsed.clone();
    if dev_n.is_some() {
        let base_pre = ids[..ids.len() - 2].join(".");
        base.pre = semver::Prerelease::new(&base_pre).unwrap_or_default();
    }
    // Key: base version, then final-beats-dev (true > false), then the counter.
    Some((base, dev_n.is_none(), dev_n.unwrap_or(0)))
}

/// True if `remote` is a strictly newer version than `current`, with dev
/// builds (`X.Y.Z-pre.dev.N`) ranking below their promoted release.
///
/// Fail-safe: if either string is not valid SemVer, returns `false` (treated
/// as "not newer"; we never offer or advance to an unparseable version).
pub(super) fn is_newer(remote: &str, current: &str) -> bool {
    match (dev_order_key(remote), dev_order_key(current)) {
        (Some(remote), Some(current)) => remote > current,
        _ => false,
    }
}

/// True if `installed` satisfies the manifest's minimum-version floor
/// (`installed >= min_version`), the skip-migration gate. Same dev-aware
/// ordering as `is_newer`: the two gates can never disagree.
///
/// Fail-closed: an unparseable floor or installed version blocks the update.
/// A no-op floor is encoded as `"0.0.0"` (every valid version satisfies it).
pub(super) fn meets_min_version(installed: &str, min_version: &str) -> bool {
    match (dev_order_key(installed), dev_order_key(min_version)) {
        (Some(installed), Some(floor)) => installed >= floor,
        _ => false,
    }
}

/// Path to the system bootstrap's protocol-version file, populated by the
/// .deb's data.tar at install time. Track 2 (`apt upgrade tidalunar`) bumps
/// this; Track 1 (in-app updater) reads it.
#[cfg(target_os = "linux")]
const SYSTEM_PROTOCOL_PATH: &str = "/usr/lib/tidalunar/SANDBOX_PROTOCOL_VERSION";

/// Read the system bootstrap's protocol-version.
///
/// `None` means the file is absent/unreadable: this is NOT a packaged `.deb`
/// install (it's a `.tar.gz` or a dev build); the cross-track gate does not
/// apply. `Some(0)` is the conservative value for a present-but-malformed file
/// on a real `.deb`. The gate only blocks when a system value is present and
/// lower than the manifest requires.
#[cfg(target_os = "linux")]
pub(super) fn read_system_sandbox_protocol() -> Option<u32> {
    read_system_sandbox_protocol_from(SYSTEM_PROTOCOL_PATH)
}

#[cfg(target_os = "linux")]
pub(super) fn read_system_sandbox_protocol_from(path: &str) -> Option<u32> {
    fs::read_to_string(path)
        .ok()
        .map(|s| s.trim().parse::<u32>().unwrap_or(0))
}

/// Compare a manifest's required protocol against the system's. Returns Ok if
/// the in-app updater can safely apply this manifest's payload, or Err with a
/// user-facing diagnostic if the system bootstrap is too old. A `None` system
/// value (no `.deb` bootstrap present) skips the gate entirely.
#[cfg(target_os = "linux")]
pub(super) fn check_sandbox_protocol(
    manifest: &super::types::Manifest,
    system_protocol: Option<u32>,
) -> Result<(), anyhow::Error> {
    let Some(system_protocol) = system_protocol else {
        return Ok(());
    };
    let required = manifest.sandbox_protocol_required.unwrap_or(0);
    if required > system_protocol {
        anyhow::bail!(
            "Update v{} requires sandbox helper protocol {}, but system has {}. \
             Run 'sudo apt upgrade tidalunar' (or download a newer .deb from \
             https://github.com/{}/{}/releases) and try again.",
            manifest.version,
            required,
            system_protocol,
            super::GITHUB_OWNER,
            super::GITHUB_REPO,
        );
    }
    Ok(())
}

/// Convenience wrapper that reads the system file fresh (no caching - apt
/// upgrade mid-session can change it) and applies the gate.
#[cfg(target_os = "linux")]
pub(super) fn enforce_sandbox_protocol_gate(
    manifest: &super::types::Manifest,
) -> Result<(), anyhow::Error> {
    let system = read_system_sandbox_protocol();
    check_sandbox_protocol(manifest, system)
}

#[cfg(test)]
#[path = "../../tests/unit/updater/util.rs"]
mod tests;
