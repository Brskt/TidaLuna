use std::fs;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use updater_contract::{STAGING_DIR, manifest_asset_name};

use crate::util::one_at_a_time::OneAtATime;

use super::UPDATER_EXE;
use super::check::check_for_update;
use super::download::download_update;
use super::staging::retire_staging;
use super::types::{
    ChannelMove, CheckOutcome, CheckSettlement, ClaimVerdict, DownloadRefusal, Manifest,
    StatusResponse, UPDATER_STATE, UpdaterPhase,
};
use super::util::exe_dir;

/// Numbers each channel switch in the order the UI thread receives them.
static CHANNEL_SEQ: AtomicU64 = AtomicU64::new(0);

/// One manual check at a time: a plugin that never awaits the answer would otherwise park a thread
/// per call on the database's blocking-call permits and send a GitHub request each. The check at
/// launch has its own flag and takes no turn here.
static CHECKING: AtomicBool = AtomicBool::new(false);

/// One apply between its channel read and its claim; past the claim, the phase refuses another.
static APPLYING: AtomicBool = AtomicBool::new(false);

/// Handle `updater.check`: manual check triggered by UI.
///
/// Answers the outcome rather than an `UpdateInfo`-or-null: the surface that asked cannot
/// say "up to date" on a check that never got through, and it settles the shared offer on
/// the way out, for the answer to outlive this reply.
pub(crate) fn handle_updater_check(callback: crate::app_state::IpcCallback) {
    // Managed installs are upgraded by the package manager; a newer version may well
    // exist that this install must not take on its own.
    if crate::util::is_managed_install() {
        reply_check(
            &callback,
            &CheckOutcome::Withheld {
                reason: "Updates for this install come from your package manager".to_string(),
            },
        );
        return;
    }

    // Not 409: the settings page reads that code as a check answered for a channel since left, and
    // discards the answer on the code alone.
    let Some(one) = OneAtATime::try_acquire(&CHECKING) else {
        crate::ipc::plugin::ipc_callback_err(&callback, 503, "a check is already running");
        return;
    };

    crate::state::rt_handle().spawn(async move {
        // Naming it moves it into the task, which holds it until the check is answered.
        let _one = one;
        // Read inside the task, not before it: this handler is entered on the CEF UI thread,
        // where waiting on the actor freezes the window for the round trip.
        let channel = match tokio::task::spawn_blocking(|| {
            crate::state::db().call_settings(crate::settings::load_update_channel)
        })
        .await
        {
            Ok(channel) => channel,
            Err(e) => {
                // Defaulting would silently answer for the stable channel, which is a wrong
                // answer for a dev-channel user rather than no answer.
                crate::verr!("[UPDATER] Channel read failed, check abandoned: {e}");
                reply_check(
                    &callback,
                    &CheckOutcome::Failed {
                        reason: "Could not read the update channel".to_string(),
                    },
                );
                return;
            }
        };
        let channel = super::UpdateChannel::from_setting(&channel);
        let outcome = check_for_update(channel).await;
        // Answered under the lock: posts to the CEF UI thread leave this runtime in its order,
        // and a cancel or another offer slipped in between would paint first.
        let mut state = UPDATER_STATE.lock().await;
        if state.settle_check(&outcome, channel) == CheckSettlement::Stale {
            reply_stale_check(&callback);
            return;
        }
        reply_check(&callback, &outcome);
    });
}

/// Answer a check on the reply protocol: a conclusion comes back as the outcome, a check
/// that reached none comes back as a failure.
///
/// The split matters to the caller's `catch`, which keeps the offer it already has: a
/// dropped connection is not grounds for painting "up to date" over a real update.
fn reply_check(callback: &crate::app_state::IpcCallback, outcome: &CheckOutcome) {
    if let CheckOutcome::Failed { reason } = outcome {
        crate::ipc::plugin::ipc_callback_err(callback, 500, reason);
        return;
    }
    match serde_json::to_string(outcome) {
        Ok(json) => crate::ipc::plugin::ipc_callback_ok(callback, &json),
        Err(e) => {
            crate::verr!("[UPDATER] Check outcome would not serialize: {e}");
            crate::ipc::plugin::ipc_callback_err(callback, 500, "check outcome not serializable");
        }
    }
}

/// Answer a check whose premise is gone: resolved under a channel this state has left, it
/// searched the wrong release list and none of what it found may reach the asker.
///
/// Answered rather than dropped, for the reason every other refusal in this file is: the surface
/// that asked painted a spinner on the click, and a request that returns nothing leaves it there
/// for the session. Keyed on the status code, never on the message, because matching a protocol
/// string by hand is how `applying` once reached a user as the error text "applying".
fn reply_stale_check(callback: &crate::app_state::IpcCallback) {
    crate::vprintln!("[UPDATER] Refused a check answer resolved under a channel since left");
    crate::ipc::plugin::ipc_callback_err(callback, 409, "channel_changed");
}

/// React to `updater.set_channel`: the channel is the input a check resolved the offer from,
/// and an offer outlives its own premise the moment that setting changes.
///
/// The caller states the event and not the consequence: nothing outside this module has to know
/// an offer is derived from a channel. It does hand over `now`, because a check resolved under
/// the old channel may still be awaiting the network, and the state needs the new premise on
/// record to refuse that answer when it lands.
pub(crate) fn channel_changed(now: super::UpdateChannel) {
    // Taken here, on the UI thread, just after the setting's write was queued: in its order.
    let seq = CHANNEL_SEQ.fetch_add(1, Ordering::Relaxed) + 1;
    crate::state::rt_handle().spawn(async move {
        // Retired under the lock that frees the phase. Deleting it in place after the lock would
        // leave the staging adoptable for as long as the deletion runs.
        let retirement = {
            let mut state = UPDATER_STATE.lock().await;
            match state.abandon_for_channel_change(seq, now) {
                ChannelMove::Unchanged | ChannelMove::Superseded => return,
                ChannelMove::Moved { staging_must_go } => {
                    staging_must_go.then(retire_staging).flatten()
                }
            }
        };
        // A staging directory is a few hundred megabytes. Deleting it stays off this task.
        if let Some(retirement) = retirement
            && let Err(e) =
                tokio::task::spawn_blocking(move || retirement.finish("a channel change")).await
        {
            crate::verr!("[UPDATER] Staging cleanup after a channel change failed: {e}");
        }
        // Announced, not left to whoever switched: this channel is open to any trusted frame,
        // and a surface still showing the old channel's build would offer a download the
        // backend refuses and an install of files that are gone.
        crate::app_state::emit_ipc_event("updater.channel_changed");
    });
}

/// Answer a refused download, and announce on the same breath the phase it refused into.
///
/// Every arm answers the asker AND says so where every surface reads it, because a reply reaches
/// one caller: the settings page read it, the toast read none of it and went on showing
/// "Downloading update..." with a dead Cancel button for a download that never started.
fn answer_refused_download(
    callback: &crate::app_state::IpcCallback,
    version: &str,
    refusal: DownloadRefusal,
) {
    match refusal {
        DownloadRefusal::NotOnOffer => {
            crate::vprintln!("[UPDATER] Refused download of v{version}: not the current offer");
            crate::ipc::plugin::ipc_callback_err(callback, 403, "not the current offer");
        }
        // Nothing to announce: a surface paints `downloading` on the click, and here that
        // paint is true: a download of this version really is running.
        DownloadRefusal::InProgress => {
            crate::ipc::plugin::ipc_callback_err(callback, 409, "download_in_progress");
        }
        DownloadRefusal::AlreadyReady => {
            crate::ipc::plugin::ipc_callback_ok(callback, "\"already_ready\"");
            crate::app_state::emit_ipc_event_with_args("updater.ready", &[version]);
        }
        DownloadRefusal::Applying => {
            crate::ipc::plugin::ipc_callback_err(callback, 409, "applying");
            crate::app_state::emit_ipc_event("updater.applying");
        }
    }
}

/// Returns immediately with "started", "download_in_progress", "already_ready", or error.
/// Every refusal that names a phase also announces it, for a surface that reads no reply to
/// still be told where it stands.
pub(crate) fn handle_updater_download(
    msg: &crate::app_state::IpcMessage,
    callback: crate::app_state::IpcCallback,
) {
    let version = msg.arg(0).to_string();

    if version.is_empty() {
        crate::ipc::plugin::ipc_callback_err(&callback, 400, "missing version argument");
        return;
    }

    // The package manager owns this install and the updater cannot write to its prefix.
    // `updater.check` refuses for that reason; the two operations that would actually write
    // there had never been asked to.
    if crate::util::is_managed_install() {
        crate::ipc::plugin::ipc_callback_err(
            &callback,
            403,
            "Updates for this install come from your package manager",
        );
        return;
    }

    crate::state::rt_handle().spawn(async move {
        let mut state = UPDATER_STATE.lock().await;

        // Only a version this state itself offered may be fetched, and only while no other
        // operation holds the phase. `answer_download` names which of the two refused, letting
        // the answer below announce the phase rather than merely report the refusal.
        if let Some(refusal) = state.answer_download(&version) {
            // The lock does not cover the answer: announcing runs a script on the CEF UI
            // thread, and nothing under this lock needs to be true while it does.
            drop(state);
            answer_refused_download(&callback, &version, refusal);
            return;
        }

        // Past the refusals above, the version is the offer's: `answer_download` admits no other.
        let Some(assets) = state
            .last_info
            .as_ref()
            .filter(|info| info.version == version)
            .map(|info| info.assets.clone())
        else {
            drop(state);
            answer_refused_download(&callback, &version, DownloadRefusal::NotOnOffer);
            return;
        };

        // The staging `Ready` stood for leaves the scan's path with the phase. Otherwise a
        // cancelled new download would leave `Idle` beside a whole staging the next scan adopts.
        let replaced = matches!(state.phase(), UpdaterPhase::Ready(_))
            .then(retire_staging)
            .flatten();

        state.begin_download(version.clone(), |token| {
            tokio::spawn(download_update(version, assets, token))
        });
        drop(state);

        crate::ipc::plugin::ipc_callback_ok(&callback, "\"started\"");
        // A trash folder's name is unique. Only a refused rename deletes by the staging's name,
        // and the new download meets that deletion when promoted before the deletion ends.
        if let Some(replaced) = replaced
            && let Err(e) =
                tokio::task::spawn_blocking(move || replaced.finish("a replaced staging")).await
        {
            crate::verr!("[UPDATER] Staging cleanup after a replaced staging failed: {e}");
        }
    });
}

pub(crate) fn handle_updater_cancel() {
    crate::state::rt_handle().spawn(async {
        let mut state = UPDATER_STATE.lock().await;
        if state.cancel_download() {
            // Emitted under the lock, which keeps the emissions in order.
            crate::app_state::emit_ipc_event("updater.cancelled");
            crate::vprintln!("[UPDATER] Download cancelled by user");
        }
    });
}

pub(crate) fn handle_updater_status(callback: crate::app_state::IpcCallback) {
    crate::state::rt_handle().spawn(async move {
        let state = UPDATER_STATE.lock().await;
        let resp = StatusResponse {
            phase: state.phase(),
            last_info: &state.last_info,
        };
        let json = serde_json::to_string(&resp).unwrap_or_else(|_| "null".into());
        crate::ipc::plugin::ipc_callback_ok(&callback, &json);
    });
}

/// Handle `updater.apply`: user confirmed, spawn updater and quit.
pub(crate) fn handle_updater_apply(msg: &crate::app_state::IpcMessage) {
    let version = msg.arg(0).to_string();

    if version.is_empty() {
        crate::vprintln!("[UPDATER] apply called without version");
        return;
    }

    if crate::util::is_managed_install() {
        crate::verr!("[UPDATER] Refused apply: this install is owned by a package manager");
        crate::app_state::emit_ipc_event_with_args(
            "updater.error",
            &["Updates for this install come from your package manager"],
        );
        return;
    }

    // Both refusals below answer the renderer as well as the log. They return before the task
    // that would emit anything is even spawned, and a click on Apply used to produce no visible
    // effect at all: no spinner, no error, the button still offering a restart that was never
    // going to happen.
    let app_dir = match exe_dir() {
        Some(d) => d,
        None => {
            crate::vprintln!("[UPDATER] Cannot resolve exe dir");
            crate::app_state::emit_ipc_event_with_args(
                "updater.error",
                &["Could not locate the application directory"],
            );
            return;
        }
    };

    let updater_path = app_dir.join(UPDATER_EXE);
    if !updater_path.exists() {
        crate::vprintln!(
            "[UPDATER] Updater binary not found at {}",
            updater_path.display()
        );
        crate::app_state::emit_ipc_event_with_args("updater.error", &["Updater is not installed"]);
        return;
    }

    let pid = std::process::id();

    // Answer as `ClaimVerdict::InFlight` does, for the same reason: a surface whose apply is
    // dropped silently keeps offering a restart.
    let Some(one) = OneAtATime::try_acquire(&APPLYING) else {
        crate::vprintln!("[UPDATER] Apply already starting, ignoring this one");
        crate::app_state::emit_ipc_event("updater.applying");
        return;
    };

    crate::state::rt_handle().spawn(async move {
        // Naming it moves it into the task; `drop(one)` below releases it after the claim.
        let one = one;
        // Read before the claim, and inside the task: this handler is entered on the CEF UI
        // thread, where waiting on the actor freezes the window for the round trip. This is
        // the premise the claim cannot re-derive when it ends: `channel` on the state is
        // `None` until a check settles, and a staged build adopted at boot settles none.
        let claimed_under = match tokio::task::spawn_blocking(|| {
            crate::state::db().call_settings(crate::settings::load_update_channel)
        })
        .await
        {
            Ok(channel) => super::UpdateChannel::from_setting(&channel),
            Err(e) => {
                // Refusing beats claiming a phase whose premise nothing could check when it
                // is handed back, the trade `updater.check` already makes on this read.
                crate::verr!("[UPDATER] Channel read failed, apply abandoned: {e}");
                crate::app_state::emit_ipc_event_with_args(
                    "updater.error",
                    &["Could not read the update channel"],
                );
                return;
            }
        };

        // One apply at a time, and nothing else enforces it: the settings button stays live
        // after the first click, and a plugin can send this message itself. Two race the
        // staging directory and spawn two updater children for the same pid, and on Linux,
        // with no install mutex, both rename over the live install. `Applying` is the phase
        // `handle_updater_download` already refuses to start on top of.
        {
            let mut state = UPDATER_STATE.lock().await;
            match state.claim_apply(&version, claimed_under) {
                ClaimVerdict::Claimed => {}
                ClaimVerdict::InFlight => {
                    crate::vprintln!("[UPDATER] Apply already in flight, ignoring this one");
                    // Answer it anyway. Dropping the request and saying nothing left the
                    // surface that made it showing the state from before the first apply,
                    // still offering a restart that can no longer be claimed. The phase is
                    // the answer: re-stating it costs nothing and settles whoever asked.
                    crate::app_state::emit_ipc_event("updater.applying");
                    return;
                }
                ClaimVerdict::NotStaged => {
                    // The claim refuses a version this state never staged, and that refusal
                    // must not be dressed as an apply that started: the surface would show a
                    // restart on its way for a version no updater child is installing.
                    crate::verr!("[UPDATER] Refused apply of v{version}: nothing staged names it");
                    crate::app_state::emit_ipc_event_with_args(
                        "updater.error",
                        &["That update is no longer the one staged; check for updates again"],
                    );
                    return;
                }
                // The setting already names stable while this staged build is a dev build, and the
                // switch's own task has not run yet: the updater child installs the staged build,
                // and nothing after this would stop it.
                ClaimVerdict::ChannelLeft => {
                    crate::verr!("[UPDATER] Refused apply of v{version}: the channel was left");
                    crate::app_state::emit_ipc_event_with_args(
                        "updater.error",
                        &["The update channel changed; check for updates again"],
                    );
                    return;
                }
            }
        }
        drop(one);

        // What the claim took, kept for the release: the version itself travels into the
        // spawn below, which hands it to a child that outlives this task.
        let claimed_version = version.clone();

        // The claim above is the only place that knows an apply started, and until this event
        // existed the settings button had no way to stop offering one: the guard silently
        // dropped the second click; the only account of the first was that nothing happened.
        crate::app_state::emit_ipc_event("updater.applying");

        crate::vprintln!(
            "[UPDATER] Spawning updater for v{version} (pid={pid}, app_dir={})",
            app_dir.display()
        );

        // Everything below leaves the UI thread: the staged manifest is read from disk.
        let spawned = crate::state::rt_handle()
            .spawn_blocking(move || {
                // The updater child applies only what is staged. A staging gone or replaced after
                // `Ready` is refused here, before the app quits.
                if !staged_names(&app_dir, &version) {
                    return Spawn::NotStaged;
                }

                let mut cmd = std::process::Command::new(&updater_path);
                // The folder as the OS names it: a lossy conversion would hand the updater child
                // a folder that does not exist.
                cmd.arg("--pid")
                    .arg(pid.to_string())
                    .arg("--version")
                    .arg(&version)
                    .arg("--app-dir")
                    .arg(&app_dir)
                    .arg("--skip-download");

                #[cfg(target_os = "windows")]
                {
                    use std::os::windows::process::CommandExt;
                    const CREATE_NO_WINDOW: u32 = 0x08000000;
                    cmd.creation_flags(CREATE_NO_WINDOW);
                }

                match cmd.spawn() {
                    Ok(_) => {
                        crate::vprintln!("[UPDATER] Updater spawned, exiting app...");
                        // Closing the window and stopping the loop are UI-thread-only per CEF's
                        // header; the exit is posted rather than finished inline.
                        crate::platform::quit::post_force_quit();
                        Spawn::Started
                    }
                    Err(e) => {
                        crate::vprintln!("[UPDATER] Failed to spawn updater: {e}");
                        Spawn::Failed
                    }
                }
            })
            .await
            .unwrap_or(Spawn::Failed);

        if spawned == Spawn::NotStaged {
            crate::verr!("[UPDATER] Refused apply of v{claimed_version}: its staging is gone");
            // The phase named a staging that no longer holds this version: back to the offer, for
            // a new download, with whatever is left there deleted.
            let retirement = {
                let mut state = UPDATER_STATE.lock().await;
                state
                    .abandon_apply(&claimed_version)
                    .then(retire_staging)
                    .flatten()
            };
            if let Some(retirement) = retirement
                && let Err(e) =
                    tokio::task::spawn_blocking(move || retirement.finish("a lost staging")).await
            {
                crate::verr!("[UPDATER] Staging cleanup after a lost staging failed: {e}");
            }
            crate::app_state::emit_ipc_event_with_args(
                "updater.error",
                &["That update is no longer the one staged; check for updates again"],
            );
        } else if spawned == Spawn::Failed {
            // The app is still running and no updater child exists: the claim goes back to the
            // offer it took, or the guard above refuses every later attempt for the rest of the
            // session. Unless the channel moved while it was held: the offer would then be one the
            // switch declined, and the staging spared is owed that switch's deletion.
            let retirement = {
                let mut state = UPDATER_STATE.lock().await;
                let staging_must_go = state.release_apply(&claimed_version, claimed_under);
                staging_must_go.then(retire_staging).flatten()
            };
            // A staging directory is a few hundred megabytes. Deleting it stays off this
            // task, as it does on the channel change that deferred it.
            if let Some(retirement) = retirement
                && let Err(e) =
                    tokio::task::spawn_blocking(move || retirement.finish("a released claim")).await
            {
                crate::verr!("[UPDATER] Staging cleanup after a released claim failed: {e}");
            }
            // And say so, in the same breath. `updater.applying` put the settings button
            // into a disabled loading state on its way in; restoring only the phase this
            // side leaves the renderer holding a restart that is no longer happening, with
            // nothing to tell it otherwise. Announced on the channel the UI already reads
            // for a failed update, because that is what this is.
            crate::app_state::emit_ipc_event_with_args(
                "updater.error",
                &["Could not start the updater"],
            );
        }
    });
}

/// What starting the updater child came to.
#[derive(PartialEq, Eq)]
enum Spawn {
    Started,
    /// No staged manifest names the claimed version.
    NotStaged,
    Failed,
}

/// Whether the staging holds a manifest for `version` and this platform. Not a trust check: the
/// updater child verifies the signature before it uses any of it.
fn staged_names(app_dir: &Path, version: &str) -> bool {
    fs::read(app_dir.join(STAGING_DIR).join(manifest_asset_name()))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<Manifest>(&bytes).ok())
        .is_some_and(|m| m.verify_release(version).is_ok() && m.verify_target().is_ok())
}

/// Handle `updater.dismiss`: user clicked "Skip this version".
pub(crate) fn handle_updater_dismiss(msg: &crate::app_state::IpcMessage) {
    let version = msg.arg(0).to_string();

    if version.is_empty() {
        return;
    }

    crate::vprintln!("[UPDATER] Dismissed version v{version}");
    let persisted = version.clone();
    crate::state::db().post_latest(crate::db::Setting::UpdateSkipVersion, move |_, conn| {
        crate::settings::save_update_skip_version(conn, &persisted);
    });

    // The setting was only half of a refusal: it is read by the automatic check alone, while
    // the offer itself lives in memory and is handed back to every surface by
    // `updater.status`. A dismissal that stopped at the setting returned the declined version
    // to the screen on the next mount.
    crate::state::rt_handle().spawn(async move {
        let retirement = {
            let mut state = UPDATER_STATE.lock().await;
            state.dismiss_offer(&version).then(retire_staging).flatten()
        };
        // A staged download is a directory of a few hundred megabytes. Deleting it stays off this
        // task.
        if let Some(retirement) = retirement
            && let Err(e) =
                tokio::task::spawn_blocking(move || retirement.finish("a dismissal")).await
        {
            crate::verr!("[UPDATER] Staging cleanup after a dismissal failed: {e}");
        }
        crate::app_state::emit_ipc_event_with_args("updater.dismissed", &[&version]);
    });
}
