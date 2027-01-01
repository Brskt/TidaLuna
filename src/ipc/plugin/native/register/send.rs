//! Handing a module to its plugin's Bun process, and settling what that process answers.

use std::path::Path;
use std::sync::Arc;

use super::RegisterAttempt;
use super::ask::ask_trust;
use crate::app_state::IpcCallback;
use crate::ipc::plugin::native::grants::{Sentinel, TrustGrants};
use crate::ipc::plugin::native::{
    PendingRegistration, clear_pending_trust_for_module, gone, native_data_dirs,
    prompt_ended_unanswered,
};
use crate::ipc::plugin::{ipc_callback_err, ipc_callback_ok};
use crate::native_runtime::{Host, resolved_root};
use crate::state::NATIVE_HOSTS;

/// The Bun process `grants` send this module to, started if the plugin has none running. Grants read
/// before a reinstall start nothing after it.
pub(super) fn ensure_native_runtime(
    reservation: &PendingRegistration,
    grants: &TrustGrants,
    data_dir: &Path,
) -> Result<Arc<Host>, String> {
    let front = crate::frontend::load::get().ok_or_else(|| {
        "Failed to start native runtime: the front files were not loaded".to_string()
    })?;
    let owner = &reservation.owner;
    let reach = grants.reach();
    reservation.while_current(|_| {
        NATIVE_HOSTS.ensure(owner, reach, || {
            let gone_owner = owner.clone();
            let host = Host::spawn(
                crate::state::rt_handle(),
                &front.native_host,
                owner.clone(),
                reach,
                data_dir,
                Arc::new(move |why| gone::host_gone(gone_owner.clone(), why)),
            )?;
            crate::vprintln!(
                "[NATIVE] Bun process started for '{}' (reach: {reach:?})",
                owner.as_str()
            );
            Ok(host)
        })
    })
}

/// Send register command to Bun, handle TRUST_REQUIRED sentinel. The answer to a dialog can change
/// which process runs the module, picked here on every attempt.
pub(super) fn do_register(mut attempt: RegisterAttempt, callback: IpcCallback) {
    let runtime = match ensure_native_runtime(
        &attempt.reservation,
        &attempt.trust_grants,
        &attempt.data_dir,
    ) {
        Ok(host) => host,
        Err(e) => {
            ipc_callback_err(&callback, 500, &e);
            return;
        }
    };
    let trust_json = attempt.trust_grants.to_json();
    // Carried per registration rather than in the child's environment: the sandbox can
    // withhold a register field from an untrusted plugin, and cannot withhold an env var
    // from anyone. The host decides who receives it; no predicate lives in two places.
    let cmd = serde_json::json!({
        "type": "register",
        "name": attempt.reservation.module(),
        "code": attempt.code,
        "trust": trust_json,
        "dataDir": attempt.data_dir.to_string_lossy(),
        // The host holds the data dir to this root on its own, on the canonical path: a second
        // check behind the name rule, which already keeps every data dir strictly inside it.
        "nativeRoot": resolved_root(&native_data_dirs()).to_string_lossy(),
        "runtimeDir": std::env::var("XDG_RUNTIME_DIR").ok(),
    });
    // Also reached from the trust retry below, possibly long after an uninstall: the one place a
    // register line is written, and the one place that checks its entry first.
    let rx = match attempt.reservation.send_if_current(runtime.reach(), || {
        runtime.send(cmd).inspect(|_| runtime.arm())
    }) {
        Ok(rx) => rx,
        Err(e) => {
            ipc_callback_err(&callback, 500, &e);
            return;
        }
    };

    crate::state::rt_handle().spawn(async move {
        let answer = rx.await;
        if let Some(progress) = &attempt.progress {
            progress.step();
        }
        match answer {
            Ok(Ok(response)) => {
                let exports = response
                    .get("exports")
                    .and_then(|v| v.as_array())
                    .map(|arr| {
                        arr.iter()
                            .filter_map(|v| v.as_str().map(String::from))
                            .collect::<Vec<_>>()
                    })
                    .unwrap_or_default();
                // Admission can be arbitrarily stale (a trust dialog may sit open indefinitely).
                // The load id catches a disable-then-enable, where the plugin is back but this is
                // not its registration; the mint below refuses an entry an uninstall took since.
                let same_load = crate::app_state::with_state(|state| {
                    state.plugin_manager.current_load_id(&attempt.plugin_url) == Some(attempt.load_id)
                })
                .unwrap_or(false);
                if !same_load {
                    crate::vprintln!(
                        "[NATIVE] Dropped '{}': the plugin went away while the registration was in flight",
                        attempt.reservation.module()
                    );
                    clear_pending_trust_for_module(attempt.reservation.module());
                    ipc_callback_err(&callback, 500, "registerNative: plugin is no longer active");
                    return;
                }
                let token = match attempt.reservation.mint(&attempt.code_hash) {
                    Ok(token) => token,
                    Err(e) => {
                        clear_pending_trust_for_module(attempt.reservation.module());
                        ipc_callback_err(&callback, 500, &e);
                        return;
                    }
                };
                let channel = format!("__LunaNative.{token}");
                crate::vprintln!(
                    "[NATIVE] Registered '{}': {} exports ({})",
                    attempt.reservation.module(),
                    exports.len(),
                    exports.join(", ")
                );
                clear_pending_trust_for_module(attempt.reservation.module());
                ipc_callback_ok(&callback, &format!("\"{channel}\""));
            }
            Ok(Err(e)) => {
                if let Some(raw) = e.strip_prefix("TRUST_REQUIRED:") {
                    // Trim stack trace - only keep the module name (first line, no whitespace)
                    let module = raw.lines().next().unwrap_or(raw).trim().to_string();

                    let row = match attempt.trust_grants.judge(&module) {
                        Sentinel::Refused => {
                            crate::vprintln!(
                                "[NATIVE] Trust previously denied for '{}' -> module '{}'",
                                attempt.reservation.module(),
                                module
                            );
                            ipc_callback_err(
                                &callback,
                                403,
                                &format!(
                                    "Plugin '{}' denied access to module '{}' (persisted)",
                                    attempt.reservation.module(),
                                    module
                                ),
                            );
                            return;
                        }
                        // Answering a sentinel for an allowed module would re-ask in a loop; one
                        // for no row of ours is the failure it is.
                        Sentinel::Granted | Sentinel::NotARow => {
                            ipc_callback_err(&callback, 500, &e);
                            return;
                        }
                        Sentinel::Ask(row) => row,
                    };

                    crate::vprintln!(
                        "[NATIVE] Trust required for '{}' -> module '{}'",
                        attempt.reservation.module(),
                        module
                    );

                    // A name the scan missed: the same dialog, with its one row.
                    let Some(answers) = ask_trust(&mut attempt, &[row]).await else {
                        prompt_ended_unanswered(&callback, attempt.reservation.module(), &module);
                        return;
                    };

                    // Denied, and this time Bun did reach it while loading: nothing to retry.
                    if !answers[0] {
                        crate::vprintln!(
                            "[NATIVE] Trust denied for '{}' -> module '{}'",
                            attempt.reservation.module(),
                            module
                        );
                        ipc_callback_err(
                            &callback,
                            403,
                            &format!(
                                "Plugin '{}' denied access to module '{}'",
                                attempt.reservation.module(),
                                module
                            ),
                        );
                        return;
                    }

                    // The attempt's reservation travels with it, keeping the retry on the same slot.
                    do_register(attempt, callback);
                    return;
                }

                crate::vprintln!(
                    "[NATIVE] Register failed for '{}': {}",
                    attempt.reservation.module(),
                    e
                );
                ipc_callback_err(&callback, 500, &e);
            }
            Err(_) => {
                ipc_callback_err(&callback, 500, "Bun response channel dropped");
            }
        }
    });
}
