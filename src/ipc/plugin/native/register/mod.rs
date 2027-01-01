mod ask;
mod send;

use crate::app_state::{IpcCallback, IpcMessage};
use crate::ipc::plugin::ipc_callback_err;
use crate::ipc::plugin::source::MAX_CODE_BYTES;
use crate::plugins::name::PluginName;

use std::path::PathBuf;

use sha2::{Digest, Sha256};

use super::grants::{Standing, TrustGrants, Unanswered};
use super::{
    MAX_ATTEMPTS_PER_MODULE, MAX_MODULES_PER_PLUGIN, PendingRegistration, ReserveRefused,
    native_data_dirs, prompt_ended_unanswered,
};
use ask::{ask_trust, row_names, scanned_rows};
use send::{do_register, ensure_native_runtime};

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
