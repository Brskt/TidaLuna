use crate::app_state::{IpcCallback, IpcMessage};
use crate::ipc::plugin::source::MAX_CODE_BYTES;
use crate::ipc::plugin::trust_prompt::recordable;
use crate::ipc::plugin::{ipc_callback_err, ipc_callback_ok};
use crate::native_runtime::{Host, resolved_root};
use crate::plugins::name::PluginName;
use crate::state::NATIVE_HOSTS;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use sha2::{Digest, Sha256};

use super::grants::{Sentinel, Standing, TrustGrants, Unanswered, save_answers};
use super::{
    MAX_ATTEMPTS_PER_MODULE, MAX_MODULES_PER_PLUGIN, PENDING_TRUST, PendingRegistration,
    ReserveRefused, TRUST_ROWS, clear_pending_trust_for_module, native_data_dirs,
    prompt_ended_unanswered, trust_row,
};

fn compute_code_hash(code: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(code.trim().as_bytes());
    base16ct::lower::encode_string(&hasher.finalize())
}

/// A module comes inline in its plugin's code, capped before it is stored: a longer one was built
/// at run time, and is refused before it is copied, hashed or sent to Bun.
fn admits_code(len: usize) -> bool {
    len <= MAX_CODE_BYTES
}

/// The Bun process `grants` send this module to, started if the plugin has none running. Grants read
/// before a reinstall start nothing after it.
fn ensure_native_runtime(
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
                Arc::new(move |why| super::gone::host_gone(gone_owner.clone(), why)),
            )?;
            crate::vprintln!(
                "[NATIVE] Bun process started for '{}' (reach: {reach:?})",
                owner.as_str()
            );
            Ok(host)
        })
    })
}

pub(in crate::ipc::plugin) fn handle_register_native(
    msg: &IpcMessage,
    plugin_id: &str,
    callback: IpcCallback,
) {
    let name = msg.arg(0).to_string();
    let code = msg.arg(1);
    if name.is_empty() || code.is_empty() {
        ipc_callback_err(&callback, 400, "registerNative: missing name or code");
        return;
    }
    if !admits_code(code.len()) {
        ipc_callback_err(
            &callback,
            413,
            &format!("registerNative: the code exceeds {MAX_CODE_BYTES} bytes"),
        );
        return;
    }
    let code = code.to_string();
    // The state read below holds the name while it waits and is admitted without weight: the file
    // part is bounded here, the plugin part by the declared name.
    if !crate::plugins::name::module_file_fits(&name) {
        ipc_callback_err(
            &callback,
            400,
            "registerNative: the module's file name is too long",
        );
        return;
    }

    // "DiscordRPC/discord.native.ts" -> "DiscordRPC"
    // "@scope/pkg/foo.native.ts" -> "@scope/pkg"
    let plugin_prefix = name
        .rsplit_once('/')
        .map(|(p, _)| p)
        .unwrap_or(&name)
        .to_string();

    // The acting plugin is the capability's, never argument 0's. Read off the argument, this only
    // ever confirmed that SOME plugin bore the claimed name. A caller naming another one got that
    // plugin's `data_dir`, inherited its trust grants whenever the code hashed the same, and could
    // hold its eight module slots until it was uninstalled.
    let plugin_url = plugin_id.to_string();

    // The load id is captured here rather than re-derived later, because it must answer "still this
    // load" after the awaits below; it is `Some` exactly when the plugin is loaded. The declared
    // name comes with it, from the same read: two reads could straddle a reload and describe two
    // different loads.
    let live = crate::app_state::with_state(|state| {
        let declared = state.plugin_manager.name_for_url(&plugin_url)?.clone();
        let load_id = state.plugin_manager.current_load_id(&plugin_url)?;
        // Admission is also a step of a load still waiting on its ack, taken under the lock its
        // watchdog looks under: either the step lands first, or the load is already gone.
        let progress = state.plugin_manager.load_progress(&plugin_url, load_id);
        if let Some(progress) = &progress {
            progress.step();
        }
        Some((declared, load_id, progress))
    })
    .flatten();
    let Some((declared_name, load_id, progress)) = live else {
        crate::vprintln!(
            "[NATIVE] Rejected registerNative for '{}': plugin not active",
            name
        );
        ipc_callback_err(
            &callback,
            500,
            &format!("registerNative: plugin '{}' is not active", plugin_prefix),
        );
        return;
    };

    // The argument still carries the MODULE file, which is its own to name; the plugin half of it
    // is a claim, and this is where it stops being taken on trust. Refused loudly rather than
    // rewritten to the declared name: a rewrite would move a plugin whose bundle disagrees with
    // its manifest to a different `data_dir`, silently leaving the data it had written behind.
    if declared_name.as_str() != plugin_prefix {
        crate::verr!(
            "[NATIVE] Refused registerNative for '{name}': the caller declares '{declared_name}', not '{plugin_prefix}'"
        );
        ipc_callback_err(
            &callback,
            403,
            "registerNative: the module names another plugin",
        );
        return;
    }

    // Admitted before the reservation: a refusal here leaves nothing to undo.
    let ticket = match crate::state::db().admit(&plugin_url, crate::db::UNWEIGHED) {
        Ok(ticket) => ticket,
        Err(refused) => {
            ipc_callback_err(
                &callback,
                503,
                &format!("registerNative refused: {refused}"),
            );
            return;
        }
    };

    // Reserved before Bun is touched; a caller looping fresh module names cannot grow its module
    // table. Held for the whole registration: the ledger only writes once Bun answers, and
    // unawaited concurrent calls would otherwise all pass the check first.
    let reservation = match PendingRegistration::reserve(&name, &declared_name) {
        Ok(reservation) => reservation,
        Err(ReserveRefused::ModuleBound) => {
            crate::vprintln!(
                "[NATIVE] Refused registerNative for '{name}': at the {MAX_MODULES_PER_PLUGIN} module bound"
            );
            ipc_callback_err(
                &callback,
                403,
                &format!(
                    "registerNative: '{plugin_prefix}' already holds {MAX_MODULES_PER_PLUGIN} modules"
                ),
            );
            return;
        }
        // Transient pressure, not a policy: the attempts in flight settle and the caller may
        // ask again.
        Err(ReserveRefused::AttemptBound) => {
            crate::vprintln!(
                "[NATIVE] Refused registerNative for '{name}': {MAX_ATTEMPTS_PER_MODULE} attempts in flight"
            );
            ipc_callback_err(
                &callback,
                503,
                "registerNative: too many registrations in flight",
            );
            return;
        }
    };

    crate::vprintln!(
        "[NATIVE] Registering module '{}' ({} bytes)",
        name,
        code.len()
    );

    let code_hash = compute_code_hash(&code);
    crate::vprintln!(
        "[NATIVE] Code hash for '{}': {} (trimmed len={})",
        name,
        &code_hash[..16],
        code.trim().len()
    );

    // One plain folder under the native root, or two for `@scope/name`: the type admits no name
    // that is the root itself or leaves it.
    let data_dir = declared_name.data_dir_under(&native_data_dirs());

    // Everything above is in-memory and stays here. The two reads leave: this handler is entered
    // on the CEF UI thread, where each actor round trip froze the window. They travel as one trip
    // because the actor hands out both connections at once, and they keep the keys they already
    // used: the manifest by the declared name, the grants by module name and code hash together.
    crate::state::rt_handle().spawn(async move {
        // Off the UI thread (judging it stats every ancestor). A data dir inside the app's own
        // files would hand a plugin write access to them.
        let inside = {
            let dir = data_dir.clone();
            tokio::task::spawn_blocking(move || {
                crate::platform::install_guard::get().is_some_and(|g| g.covers(&dir))
            })
            .await
        };
        let read = match inside {
            Ok(false) => read_state(ticket, &declared_name, &name, &code_hash).await,
            Ok(true) => Err(StateRefusal::InsideTheApp),
            Err(e) => Err(StateRefusal::NotRead(e.to_string())),
        };

        let (manifest, decisions) = match read {
            Ok(pair) => pair,
            Err(StateRefusal::InsideTheApp) => {
                crate::verr!(
                    "[NATIVE] Refused a plugin data dir inside TidaLunar's own files: {}",
                    data_dir.display()
                );
                ipc_callback_err(&callback, 403, "registerNative: data dir is not usable");
                return;
            }
            Err(StateRefusal::SharedByCase) => {
                crate::verr!(
                    "[NATIVE] Refused the data dir of {:?}: another installed plugin has the same name in another case",
                    declared_name.as_str()
                );
                ipc_callback_err(
                    &callback,
                    403,
                    "registerNative: another installed plugin has this name in another case",
                );
                return;
            }
            // Without an answer, a case twin could share this folder unseen: the folder is not
            // handed out.
            Err(StateRefusal::TwinUnreadable(e)) => {
                crate::verr!(
                    "[NATIVE] Could not check {:?} for a case twin: {e}",
                    declared_name.as_str()
                );
                ipc_callback_err(
                    &callback,
                    500,
                    "registerNative: could not read plugin state",
                );
                return;
            }
            // These two refuse rather than register with no grants read: an empty map reads as
            // "nothing was ever trusted", and would re-prompt modules answered or pass refused ones.
            Err(StateRefusal::TrustUnreadable(e)) => {
                crate::verr!("[NATIVE] Could not read the trust decisions of {name}: {e}");
                ipc_callback_err(
                    &callback,
                    500,
                    "registerNative: could not read plugin state",
                );
                return;
            }
            // A full queue is transient, not unreadable state: the caller may ask again.
            Err(StateRefusal::NotQueued(full)) => {
                ipc_callback_err(&callback, 503, &format!("registerNative refused: {full}"));
                return;
            }
            Err(StateRefusal::NotRead(e)) => {
                crate::verr!("[NATIVE] registerNative state read did not run: {e}");
                ipc_callback_err(
                    &callback,
                    500,
                    "registerNative: could not read plugin state",
                );
                return;
            }
        };
        // Only the trust dialog shows the manifest, and its author block is the plugin's own
        // claim: an unreadable manifest leaves that block out, with the reason in the log.
        let manifest_json = manifest
            .unwrap_or_else(|e| {
                crate::verr!(
                    "[NATIVE] Could not read the manifest of {:?}: {e}",
                    declared_name.as_str()
                );
                None
            })
            .unwrap_or_default();
        let trust_grants =
            TrustGrants::from_decisions(decisions.into_iter().map(|d| (d.module, d.granted)));

        // Started only now: the barrier creates the data dir and opens it to the process. The scan
        // runs where the stored grants send the module, and a known answer starts one process only.
        let scanner = match ensure_native_runtime(&reservation, &trust_grants, &data_dir) {
            Ok(host) => host,
            Err(e) => {
                ipc_callback_err(&callback, 500, &e);
                return;
            }
        };
        let scanned = scanned_rows(&scanner, &code).await;
        if let Some(progress) = &progress {
            progress.step();
        }
        let mut attempt = RegisterAttempt {
            code,
            code_hash,
            trust_grants,
            manifest_json,
            data_dir,
            plugin_url,
            load_id,
            progress,
            reservation,
        };
        // One dialog for what the file needs, before it runs, not one per evaluation stopping at
        // the first. Only unanswered rows: a stored refusal is never asked again nor turned into an
        // allow. A denied row does not stop the registration; the gate refuses a module reaching it.
        let rows: Vec<Unanswered> = scanned
            .into_iter()
            .filter_map(|row| match attempt.trust_grants.standing(row) {
                Some(Standing::Unanswered(row)) => Some(row),
                _ => None,
            })
            .collect();
        if !rows.is_empty() && ask_trust(&mut attempt, &rows).await.is_none() {
            prompt_ended_unanswered(&callback, attempt.reservation.module(), &row_names(&rows, ", "));
            return;
        }
        do_register(attempt, callback);
    });
}

/// The rows `code` names in a literal `require`, from a scan Bun runs without
/// evaluating anything. A hint: a scan that fails or misses a name leaves it to the sentinel,
/// one row at a time, and the gate in Bun decides what loads either way.
async fn scanned_rows(runtime: &Host, code: &str) -> Vec<&'static str> {
    let Ok(rx) = runtime.send(serde_json::json!({ "type": "scan", "code": code })) else {
        return Vec::new();
    };
    let Ok(Ok(response)) = rx.await else {
        return Vec::new();
    };
    let found: Vec<&'static str> = response
        .get("required")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter_map(trust_row)
        .collect();
    TRUST_ROWS
        .iter()
        .map(|(row, _)| *row)
        .filter(|row| found.contains(row))
        .collect()
}

fn row_names(rows: &[Unanswered], separator: &str) -> String {
    rows.iter()
        .map(|row| row.row())
        .collect::<Vec<_>>()
        .join(separator)
}

/// Ask the user about `rows`, record the answers and fold them into the attempt's grants. Returns
/// the answers that hold (an allow the store turned down stays a refusal); `None` when the prompt
/// ended unanswered (closed, abandoned, never shown): nothing recorded, the next load asks again.
async fn ask_trust(attempt: &mut RegisterAttempt, rows: &[Unanswered]) -> Option<Vec<bool>> {
    // Until the caller has dispatched what comes next, the ack watchdog waits on the user.
    let _user = attempt.progress.as_ref().map(|progress| progress.wait());
    // Attempts of one load asking the same rows share a dialog. The dialog answers the prompt it
    // was opened for and no other; a prompt of another load is abandoned and re-opened.
    let entered = PENDING_TRUST.enter(
        attempt.reservation.module(),
        &row_names(rows, ","),
        attempt.load_id,
    );
    let mut waiting = entered.waiting;
    if let Some(answerer) = entered.answerer {
        let names: Vec<&'static str> = rows.iter().map(|row| row.row()).collect();
        let dialog_rx = crate::ui::trust_dialog::show_trust_dialog(
            attempt.reservation.module(),
            &names,
            &attempt.manifest_json,
        );
        let count = rows.len();
        // The answer is broadcast without ending the prompt: late attempts of the load still
        // dedup against it. The prompt ends once the decision is written.
        crate::state::rt_handle().spawn(async move {
            match dialog_rx.await {
                Ok(crate::ui::trust_dialog::TrustReply::Answered(answers))
                    if answers.len() == count =>
                {
                    answerer.answer(answers)
                }
                // Closed, a malformed answer, or a window gone away: nobody decided anything.
                _ => answerer.withdraw(),
            }
        });
    }

    let Some(answers) = recordable(waiting.decide().await) else {
        PENDING_TRUST.finish(&waiting);
        crate::vprintln!(
            "[NATIVE] Trust prompt for '{}' -> {} ended unanswered",
            attempt.reservation.module(),
            row_names(rows, ", ")
        );
        return None;
    };

    // Recorded in one closure: a reinstall lands before every row of the answer or after all of them.
    let held = {
        let hash = attempt.code_hash.clone();
        let plugin = attempt.reservation.module().to_string();
        let asked = rows.to_vec();
        let clicked = answers.to_vec();
        let gate = waiting.gate();
        // Awaited: the dedup key below may only go once this write is committed, or a later caller
        // would find neither key nor row and prompt again. No queue a plugin filled can refuse a
        // user's decision; the attempt bound caps how many one click queues.
        let write = move |_: &mut rusqlite::Connection, conn: &mut rusqlite::Connection| {
            // Checked on the actor, where an uninstall or a reinstall also runs: either
            // abandoned the prompt first or clears the rows after. On the waiter's side, a
            // grant read before it would be written after it.
            if !gate.is_open() {
                return None;
            }
            // Unreadable, the store is not written: the answer applies for this session only and
            // the next load asks again, as for a save that fails.
            Some(
                save_answers(conn, &hash, &plugin, &asked, &clicked).unwrap_or_else(|e| {
                    crate::verr!("[NATIVE] Could not read the trust of {plugin} to save it: {e}");
                    clicked
                }),
            )
        };
        match crate::state::db().write_decided(write).await {
            Ok(held) => held,
            Err(dropped) => {
                // The actor stopped or the write panicked. The key still goes below: dropping it
                // makes the next caller re-prompt, as an unsaved decision must; keeping it would
                // dedup that caller against a grant nothing recorded.
                crate::verr!("[NATIVE] Trust write did not run: {dropped}");
                Some(answers.to_vec())
            }
        }
    };
    PENDING_TRUST.finish(&waiting);
    // Abandoned between the answer and the write: nothing was recorded.
    let held = held.filter(|_| waiting.gate().is_open())?;
    for (row, (&clicked, &kept)) in rows.iter().zip(answers.iter().zip(&held)) {
        if clicked && !kept {
            crate::verr!(
                "[NATIVE] Kept the stored refusal of '{}' -> {}: an allow from an older dialog",
                attempt.reservation.module(),
                row.row()
            );
        }
    }
    attempt.trust_grants.record(rows, &held);
    Some(held)
}

/// Why a registration is refused before any trust dialog: its data dir cannot be handed out, or
/// what the user decided cannot be read.
enum StateRefusal {
    InsideTheApp,
    /// Another installed plugin's name differs only by case: one folder where case is ignored.
    SharedByCase,
    /// The check for a case twin could not read the store.
    TwinUnreadable(rusqlite::Error),
    TrustUnreadable(rusqlite::Error),
    NotQueued(crate::db::QueueFull),
    /// The read never answered: the check before it or the actor failed.
    NotRead(String),
}

/// Reads, under `ticket`, the manifest and the trust decisions the registration needs.
async fn read_state(
    ticket: crate::db::Ticket,
    declared: &PluginName,
    plugin: &str,
    hash: &str,
) -> Result<
    (
        rusqlite::Result<Option<String>>,
        Vec<crate::native_runtime::trust::TrustDecision>,
    ),
    StateRefusal,
> {
    let (declared, plugin, hash) = (declared.clone(), plugin.to_string(), hash.to_string());
    let reading = crate::state::db()
        .read_with(ticket, move |pc, sc| {
            // A case twin installed before names were unique in any case shares this folder
            // wherever the file system ignores case.
            if crate::plugins::store::case_twin_installed(pc, &declared)
                .map_err(StateRefusal::TwinUnreadable)?
            {
                return Err(StateRefusal::SharedByCase);
            }
            let manifest = crate::plugins::store::manifest_of(pc, &declared);
            let decisions = crate::native_runtime::trust::load_trust(sc, &plugin, &hash)
                .map_err(StateRefusal::TrustUnreadable)?;
            Ok((manifest, decisions))
        })
        .map_err(StateRefusal::NotQueued)?;
    reading
        .await
        .map_err(|dropped| StateRefusal::NotRead(dropped.to_string()))?
}

/// One registration attempt. These values all travel together through the trust retry, and the
/// reservation has to travel with them: the slot is held for the whole attempt chain, not per call.
struct RegisterAttempt {
    code: String,
    code_hash: String,
    trust_grants: TrustGrants,
    manifest_json: String,
    data_dir: PathBuf,
    /// The plugin this attempt was admitted for, and which load of it. Admission came before an
    /// unbounded wait: the mint checks this load is still the plugin's current one.
    plugin_url: String,
    load_id: u64,
    /// What the load's ack watchdog reads, while the load still waits on its ack.
    progress: Option<std::sync::Arc<crate::plugins::manager::LoadProgress>>,
    /// Held from dispatch until the attempt settles, then released by `Drop`. Also the owner of the
    /// module name, read through `module()`.
    reservation: PendingRegistration,
}

/// Send register command to Bun, handle TRUST_REQUIRED sentinel. The answer to a dialog can change
/// which process runs the module, picked here on every attempt.
fn do_register(mut attempt: RegisterAttempt, callback: IpcCallback) {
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
