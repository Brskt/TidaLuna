use std::sync::atomic::AtomicBool;

use updater_contract::{TARGET, manifest_asset_name};

use crate::util::one_at_a_time::OneAtATime;

use super::UpdateChannel;
use super::staging::retire_staging;
use super::types::{
    Announcement, CheckOutcome, CheckSettlement, StagedVerdict, UPDATER_STATE, UpdateInfo,
};
use super::util::{
    MAX_MANIFEST_BYTES, Paused, detect_staged_update, dev_order_key, fetch_capped,
    fetch_gh_releases, is_newer,
};

/// At most one unasked check runs at a time, the launch's or TIDAL's hourly one. The hourly one
/// arrives on a channel open to every trusted frame; unguarded, a plugin could loop it into
/// concurrent GitHub requests.
static UNASKED: AtomicBool = AtomicBool::new(false);

/// Check for updates from GitHub Releases on the given channel.
///
/// Every exit names what it concluded. A caller has to tell "nothing to install" from "the
/// check never got through" before it can know whether an offer already on screen was
/// disproved or merely left unconfirmed.
pub(crate) async fn check_for_update(channel: UpdateChannel) -> CheckOutcome {
    let current_version = env!("CARGO_PKG_VERSION");

    crate::vprintln!(
        "[UPDATER] Checking for updates (current: v{current_version}, channel: {channel:?})..."
    );

    let client = &*crate::state::CORE_CLIENT;

    // Enumerate releases instead of GitHub's `releases/latest`: the fork
    // inherits upstream releases whose tags outrank ours on raw numbers, and
    // only a release carrying this platform's manifest is installable; the
    // pick is "newest installable", not "newest published".
    let releases = match fetch_gh_releases(client).await {
        Ok(r) => r,
        Err(e) => {
            crate::vprintln!("[UPDATER] Failed to fetch releases: {e:#}");
            let reason = match e.downcast_ref::<Paused>() {
                Some(paused) => paused.to_string(),
                None => "Could not reach the release list".to_string(),
            };
            return CheckOutcome::Failed { reason };
        }
    };

    let manifest_name = manifest_asset_name();
    let release = releases
        .into_iter()
        .filter(|r| !r.draft && (channel == UpdateChannel::Dev || !r.prerelease))
        .filter(|r| r.assets.iter().any(|a| a.name == manifest_name))
        .filter_map(|r| {
            let v = r.tag_name.strip_prefix('v').unwrap_or(&r.tag_name);
            dev_order_key(v).map(|key| (key, r))
        })
        .max_by(|a, b| a.0.cmp(&b.0))
        .map(|(_, r)| r);
    let Some(release) = release else {
        // The list was read: no release on this channel carries this platform's manifest.
        // That answers what is installable rather than failing to find out.
        crate::vprintln!("[UPDATER] No installable release found for {TARGET}");
        return CheckOutcome::UpToDate;
    };

    // Extract version from tag (strip leading 'v')
    let remote_version = release
        .tag_name
        .strip_prefix('v')
        .unwrap_or(&release.tag_name);

    // Anti-downgrade: only update if remote > current
    if !is_newer(remote_version, current_version) {
        crate::vprintln!("[UPDATER] Up to date (remote: v{remote_version})");
        return CheckOutcome::UpToDate;
    }

    crate::vprintln!("[UPDATER] Update available: v{remote_version}");

    // Find manifest for our platform
    let Some(manifest_asset) = release.assets.iter().find(|a| a.name == manifest_name) else {
        // The filter above already required this asset. Losing it here means the release
        // changed under the check, not that there is nothing to install.
        crate::vprintln!("[UPDATER] Manifest {manifest_name} gone from v{remote_version}");
        return CheckOutcome::Failed {
            reason: "The release changed while it was being read".to_string(),
        };
    };

    let manifest_body = match fetch_capped(
        client,
        &manifest_asset.browser_download_url,
        MAX_MANIFEST_BYTES,
        "manifest",
    )
    .await
    {
        Ok(body) => body,
        Err(e) => {
            crate::vprintln!("[UPDATER] Failed to download manifest: {e:#}");
            return CheckOutcome::Failed {
                reason: "Could not download the update manifest".to_string(),
            };
        }
    };
    let manifest: super::types::Manifest = match serde_json::from_slice(&manifest_body) {
        Ok(m) => m,
        Err(e) => {
            crate::vprintln!("[UPDATER] Failed to parse manifest: {e}");
            return CheckOutcome::Failed {
                reason: "The update manifest could not be parsed".to_string(),
            };
        }
    };

    // Verify target matches
    if let Err(e) = manifest.verify_target() {
        crate::vprintln!("[UPDATER] {e}");
        return CheckOutcome::Failed {
            reason: "The update manifest is not for this platform".to_string(),
        };
    }
    // The download refuses a release whose manifest names another version; offering it would
    // send the user into a download that always fails.
    if let Err(e) = manifest.verify_release(remote_version) {
        crate::vprintln!("[UPDATER] v{remote_version} not offered: {e}");
        return CheckOutcome::Withheld {
            reason: format!("v{remote_version} cannot be installed: {e}"),
        };
    }

    // Advisory only: the authoritative gates run in download.rs, after the signature check;
    // these just avoid offering an update that would be rejected.
    if !super::util::meets_min_version(current_version, &manifest.min_version) {
        crate::vprintln!(
            "[UPDATER] v{remote_version} requires installed >= v{} (have v{current_version}); not offering",
            manifest.min_version
        );
        return CheckOutcome::Withheld {
            reason: format!(
                "v{remote_version} needs v{} or newer installed first",
                manifest.min_version
            ),
        };
    }
    let mark = super::highwater::load(&crate::state::cache_data_dir());
    if !is_newer(&manifest.version, &mark) {
        crate::vprintln!(
            "[UPDATER] v{} not newer than highest installed v{mark}; not offering (anti-rollback)",
            manifest.version
        );
        return CheckOutcome::UpToDate;
    }

    // Linux-only: advisory check that the system bootstrap supports the
    // manifest's required sandbox-helper protocol. Catches the "user has not
    // run apt upgrade yet" case early, sparing bandwidth on a download we'd
    // refuse to apply. The authoritative gate (after signature verification) runs in
    // `download_update_inner` and again in the updater's `verify_prestaged`.
    // The reason travels as the outcome, not on a channel of its own: whoever asked reads it
    // in the reply, and the automatic check announces it. A second channel carrying the same
    // string is one that nothing is obliged to listen to.
    #[cfg(target_os = "linux")]
    if let Err(e) = super::util::enforce_sandbox_protocol_gate(&manifest) {
        crate::vprintln!("[UPDATER] {e}");
        return CheckOutcome::Withheld {
            reason: format!("{e}"),
        };
    }

    let archive_name = if manifest.delta_from.as_deref() == Some(current_version) {
        super::delta_archive_name(remote_version)
    } else {
        super::archive_name(remote_version)
    };
    let download_size = release
        .assets
        .iter()
        .find(|a| a.name == archive_name)
        .map_or(0, |a| a.size);

    CheckOutcome::Available {
        info: UpdateInfo {
            version: remote_version.to_string(),
            download_size,
            assets: release.assets,
        },
    }
}

/// Trigger the update check and notify the frontend if an update is available.
/// Called on the CEF UI thread when the app page first loads, after login or not, and on TIDAL's
/// hourly `checkForUpdatesSilently`; the check itself runs on the tokio runtime.
pub(crate) fn trigger_update_check() {
    // Managed installs (Nix, etc.) are upgraded by the package manager and the
    // updater can't write to the read-only prefix; skip, leaving no toast.
    if crate::util::is_managed_install() {
        crate::vprintln!("[UPDATER] Managed install; in-app updater disabled");
        return;
    }
    // An unasked check already running answers for this one.
    let Some(one) = OneAtATime::try_acquire(&UNASKED) else {
        return;
    };

    crate::state::rt_handle().spawn(async move {
        // Naming it moves it into the task, which holds it until the task ends.
        let _one = one;
        // Read inside the task: this function is entered on the CEF UI thread, where waiting on
        // the actor freezes the window for the round trip.
        let settings = tokio::task::spawn_blocking(|| {
            crate::state::db().call_settings(|conn| {
                (
                    crate::settings::load_update_auto_check(conn),
                    crate::settings::load_update_skip_version(conn),
                    crate::settings::load_update_channel(conn),
                )
            })
        })
        .await;
        let (auto_check, skip_version, channel) = match settings {
            Ok(settings) => settings,
            Err(e) => {
                // A default would check the stable channel, which is wrong for a dev-channel user.
                crate::verr!("[UPDATER] Settings read failed, check abandoned: {e}");
                return;
            }
        };
        if !auto_check {
            crate::vprintln!("[UPDATER] Auto-check disabled");
            return;
        }
        let channel = UpdateChannel::from_setting(&channel);

        // Check if a previous session left a valid pre-downloaded staging. The scan runs under the
        // lock that every retirement takes, which keeps it from adopting a staging on its way out;
        // the lock is released before the network call.
        let retirement = {
            let mut state = UPDATER_STATE.lock().await;
            match detect_staged_update() {
                None => None,
                // What the scan found may belong to an operation this state already runs:
                // `take_staged` decides.
                Some(staged) => {
                    match state.take_staged(&staged, skip_version.as_deref(), channel) {
                        StagedVerdict::Adopted => {
                            crate::vprintln!(
                                "[UPDATER] Found pre-downloaded staging for v{staged}"
                            );
                            crate::app_state::emit_ipc_event_with_args("updater.ready", &[&staged]);
                            return;
                        }
                        StagedVerdict::Declined => {
                            crate::vprintln!(
                                "[UPDATER] Staged v{staged} is dismissed, cleaning up"
                            );
                            retire_staging().map(|r| (r, "a dismissed staging"))
                        }
                        StagedVerdict::OtherChannel => {
                            crate::vprintln!("[UPDATER] Staged v{staged} is of another channel");
                            retire_staging().map(|r| (r, "a staging of another channel"))
                        }
                        // Whatever holds the phase answers for this install already, and it will
                        // announce its own end. The release list has nothing to add meanwhile.
                        StagedVerdict::Busy => {
                            crate::vprintln!(
                                "[UPDATER] Staged v{staged} left to the operation already running"
                            );
                            return;
                        }
                    }
                }
            }
        };
        if let Some((retirement, after)) = retirement
            && let Err(e) = tokio::task::spawn_blocking(move || retirement.finish(after)).await
        {
            crate::verr!("[UPDATER] Staging cleanup after {after} failed: {e}");
        }

        let outcome = check_for_update(channel).await;

        // Held to the end: a download claimed or a dismissal made in between would falsify the
        // announcement.
        let mut state = UPDATER_STATE.lock().await;
        let settlement = state.settle_unasked_check(&outcome, channel, skip_version.as_deref());
        match settlement {
            CheckSettlement::Settled => {}
            // An answer for a channel the user has left is announced to nobody: it searched
            // the wrong release list, and `updater.channel_changed` has already told every
            // surface to drop what that channel produced.
            CheckSettlement::Stale => {
                crate::vprintln!("[UPDATER] Check answered for a channel since left; discarding");
            }
            CheckSettlement::Skipped => crate::vprintln!("[UPDATER] Skipping dismissed version"),
            CheckSettlement::Held => {
                crate::vprintln!("[UPDATER] Update found while one is in progress; held");
            }
        }

        // A newer version a gate refuses is announced as withheld: left silent, the user would
        // only notice that updates had stopped arriving.
        match settlement.announcement(&outcome) {
            Announcement::Available(info) => {
                crate::app_state::emit_ipc_event_with_data("updater.available", info);
                crate::vprintln!(
                    "[UPDATER] Notified frontend: v{} ({} bytes)",
                    info.version,
                    info.download_size
                );
            }
            Announcement::Withheld(reason) => {
                crate::app_state::emit_ipc_event_with_args("updater.withheld", &[reason]);
            }
            Announcement::Nothing => {}
        }
    });
}
