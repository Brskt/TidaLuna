//! Bringing an installed plugin to the version its url serves now: `plugin.update` stores it for
//! the Reload button and the live-reload poll, which restart the plugin themselves;
//! `plugin.update_all` stores and restarts once per launch, behind its setting.

use super::inject::{Injected, PassDuty};
use super::ipc_callback_ok;
use super::jsrt::PassGuard;
use super::source::{Manifest, PluginData};
use crate::app_state::{IpcCallback, IpcMessage, with_state};
use crate::db::DbActor;
use crate::plugins::store::{StoredPlugin, UpdateOutcome};
use futures_util::StreamExt as _;
use rusqlite::Connection;
use std::collections::HashSet;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, Mutex};

/// The urls with an update in flight. A second update of one url is refused, never queued.
static UPDATING: LazyLock<Mutex<HashSet<String>>> = LazyLock::new(Default::default);

struct Turn(String);

impl Turn {
    fn take(url: &str) -> Option<Turn> {
        let mut updating = UPDATING.lock().unwrap_or_else(|e| e.into_inner());
        updating
            .insert(url.to_string())
            .then(|| Turn(url.to_string()))
    }
}

impl Drop for Turn {
    fn drop(&mut self) {
        let mut updating = UPDATING.lock().unwrap_or_else(|e| e.into_inner());
        updating.remove(&self.0);
    }
}

/// Set once the launch check has run; a later page reload does not run it again.
static LAUNCH_CHECK_RAN: AtomicBool = AtomicBool::new(false);

/// What `plugin.update` found at the source and did with it. Named, not coded: the poll restarts,
/// retries or gives up on the kind, and one error code stood for kinds that need opposite answers.
/// `hash` is the code's, the one `plugin.check_hash` reports.
#[derive(serde::Serialize)]
#[serde(tag = "outcome", rename_all = "camelCase")]
enum Pulled {
    /// A new version is stored; the plugin still runs the old one until restarted.
    Updated {
        hash: String,
        manifest: String,
    },
    UpToDate {
        hash: String,
    },
    /// The source's version is refused, and will be until the source changes.
    Refused {
        hash: String,
        reason: String,
    },
    /// Refused for a reason outside the source (its dependencies are not enabled): worth asking again.
    Blocked {
        reason: String,
    },
    /// The source could not be read, or this machine could not take the version: worth asking again.
    Unavailable {
        reason: String,
    },
    /// Another update of this plugin is running.
    Busy,
    Gone,
}

/// What the launch check made of a stored update.
enum Restarted {
    Yes,
    /// Not running: the stored version is the one its next enable or launch loads.
    NotLive,
    /// Left running as it was, for the reason given; the new version loads at the next launch.
    Deferred(String),
    /// The new code failed to load and its flag was written off, as any failed load does.
    Disabled(String),
    /// The old load is gone and nothing new runs, but the flag stays as the user set it: the
    /// failure was this machine's, or turning the plugin off failed. The next launch loads the
    /// stored version.
    Stopped(String),
    /// The session or page ended or closed under the restart: nothing is owed and nothing may be
    /// written or said.
    SessionEnded,
}

pub(super) fn handle_plugin_update(msg: &IpcMessage, callback: IpcCallback) {
    let url = msg.arg(0).to_string();
    crate::state::rt_handle().spawn(async move {
        let pulled = match Turn::take(&url) {
            Some(_turn) => pull(&url, DbLane::Admitted(super::plugin_db::PAGE)).await,
            None => Pulled::Busy,
        };
        let json = serde_json::to_string(&pulled).unwrap_or_else(|_| "null".to_string());
        ipc_callback_ok(&callback, &json);
    });
}

/// Answers at once: the check runs on its own, as many plugins at once as their fetch lane has
/// permits, and what changes reaches the page as `jsrt.plugin_updated`. Without a session nothing
/// runs and the launch keeps its check for the page that follows the login.
pub(super) fn handle_plugin_update_all(callback: IpcCallback) {
    ipc_callback_ok(&callback, "true");
    if !super::jsrt::session_for_plugins() || LAUNCH_CHECK_RAN.swap(true, Ordering::SeqCst) {
        return;
    }
    crate::state::rt_handle().spawn(async {
        let read = tokio::task::spawn_blocking(|| {
            crate::state::db().call(|pc, sc| {
                if !crate::settings::load_plugin_update_at_boot(sc) {
                    return Vec::new();
                }
                crate::plugins::store::enabled_urls(pc)
            })
        })
        .await;
        let urls: Vec<String> = read.unwrap_or_default();
        // A plugin served from this machine is one being written: replacing it at each launch
        // would undo the developer's own reloads. Only as many checks as the lane has permits hold
        // a stored version at once, though a manual update's permit can keep one waiting with it.
        futures_util::stream::iter(urls.into_iter().filter(|url| !is_loopback(url)))
            .for_each_concurrent(super::source::INSTALLED_FETCHES_AT_ONCE, launch_check)
            .await;
    });
}

/// One plugin of the launch check. The restart runs under the same turn as the store: a Reload
/// clicked meanwhile finds the plugin busy instead of restarting it alongside.
async fn launch_check(url: String) {
    let Some(_turn) = Turn::take(&url) else {
        return;
    };
    match pull(&url, DbLane::Call).await {
        Pulled::Updated { .. } => match restart_live(&url).await {
            Restarted::Yes | Restarted::NotLive => {}
            Restarted::Deferred(why) => {
                crate::vprintln!("[PLUGIN] '{url}' runs its update from the next launch: {why}");
            }
            Restarted::Disabled(why) | Restarted::Stopped(why) => {
                crate::vprintln!("[PLUGIN] '{url}' did not restart on its update: {why}");
            }
            Restarted::SessionEnded => {
                crate::vprintln!("[PLUGIN] '{url}' restart abandoned: the session or page ended");
            }
        },
        Pulled::Refused { reason, .. }
        | Pulled::Blocked { reason }
        | Pulled::Unavailable { reason } => {
            crate::vprintln!("[PLUGIN] '{url}' not updated: {reason}");
        }
        Pulled::UpToDate { .. } | Pulled::Busy | Pulled::Gone => {}
    }
}

/// Every way a url names this machine: `localhost` and its subdomains (RFC 6761), loopback and
/// unspecified addresses, IPv4 ones written as IPv6.
fn is_loopback(url: &str) -> bool {
    use url::Host;
    url::Url::parse(url).is_ok_and(|parsed| match parsed.host() {
        Some(Host::Domain(domain)) => {
            let domain = domain.trim_end_matches('.').to_ascii_lowercase();
            domain == "localhost" || domain.ends_with(".localhost")
        }
        Some(Host::Ipv4(ip)) => ip.is_loopback() || ip.is_unspecified(),
        Some(Host::Ipv6(ip)) => match ip.to_ipv4_mapped() {
            Some(v4) => v4.is_loopback() || v4.is_unspecified(),
            None => ip.is_loopback() || ip.is_unspecified(),
        },
        None => false,
    })
}

impl Manifest {
    /// A made-up manifest replaces only a made-up one: a `.json` missing for a moment must not
    /// drop a real manifest's dependencies and type.
    fn replaces(&self, stored: &str) -> bool {
        match self {
            Manifest::Served(_) => true,
            Manifest::MadeUp(_) => super::source::is_legacy_manifest(stored),
        }
    }
}

/// How [`pull`] reaches the database. A `plugin.update` is admitted against a source and refused
/// once that source spent its allowance. The launch check waits instead: its flag is set before it
/// runs, and a refusal would skip the plugin for the whole launch.
#[derive(Clone, Copy)]
enum DbLane {
    Admitted(&'static str),
    Call,
}

impl DbLane {
    async fn stored(self, db: &DbActor, url: &str) -> Result<Option<StoredPlugin>, String> {
        let key = url.to_string();
        let read = move |plugins: &mut Connection, _: &mut Connection| {
            crate::plugins::store::stored(plugins, &key)
        };
        let stored = match self {
            Self::Admitted(source) => db
                .read_admitted(source, url.len(), read)
                .map_err(|refused| refused.to_string())?
                .await
                .map_err(|dropped| dropped.to_string())?,
            Self::Call => {
                let db = db.clone();
                blocking(move || db.call(read)).await?
            }
        };
        stored.map_err(|e| format!("DB error: {e}"))
    }

    /// Unweighed: its code, manifest and name are each under a cap, and the url's update turn lets
    /// one write per url through, for a url the admitted read found installed. Weighed, code past
    /// the byte allowance would be refused for good.
    async fn update(
        self,
        db: &DbActor,
        url: String,
        name: String,
        manifest: String,
        code: String,
        hash: String,
    ) -> Result<UpdateOutcome, String> {
        let write = move |plugins: &mut Connection, _: &mut Connection| {
            crate::plugins::store::update(plugins, &url, &name, &manifest, &code, &hash)
        };
        let outcome = match self {
            Self::Admitted(source) => db
                .write_admitted(source, crate::db::UNWEIGHED, write)
                .map_err(|refused| refused.to_string())?
                .await
                .map_err(|dropped| dropped.to_string())?,
            Self::Call => {
                let db = db.clone();
                blocking(move || db.call(write)).await?
            }
        };
        outcome.map_err(|e| format!("DB error: {e}"))
    }
}

/// Stores the version the source serves if it may replace the stored one. Restarts nothing: the
/// caller holds the plugin's turn and decides.
async fn pull(url: &str, lane: DbLane) -> Pulled {
    let db = crate::state::db();
    let stored = match lane.stored(db, url).await {
        Ok(Some(stored)) => stored,
        Ok(None) => return Pulled::Gone,
        Err(why) => return unavailable(why),
    };
    let PluginData {
        name,
        manifest,
        code,
        hash,
    } = match fetch(url, &stored).await {
        Ok(fetched) => fetched,
        Err(why) => return unavailable(why),
    };
    let manifest = manifest.into_string();
    if manifest == stored.manifest && code == stored.code {
        return Pulled::UpToDate { hash };
    }
    if let Err(refused) = crate::plugins::name::PluginName::parse(&name) {
        return refused_as(hash, refused.to_string());
    }
    if let Err(why) = super::install::check_luna_type(&manifest) {
        return refused_as(hash, why);
    }
    let filename = crate::plugins::transpiled::source_name(url);
    let checked = {
        let (source, filename) = (code.clone(), filename.clone());
        blocking(move || crate::plugins::transpile_helper::transpile(&source, &filename))
    };
    let js = match checked.await {
        Ok(Ok(js)) => js,
        Ok(Err(crate::plugins::transpile_helper::Failure::Source(e))) => {
            return refused_as(hash, format!("The new version does not compile: {e}"));
        }
        Ok(Err(crate::plugins::transpile_helper::Failure::Helper(e))) => {
            return unavailable(format!("Cannot prepare plugins: {e}"));
        }
        Err(why) => return unavailable(why),
    };
    let outcome = lane
        .update(
            db,
            url.to_string(),
            name.clone(),
            manifest.clone(),
            code.clone(),
            hash.clone(),
        )
        .await;
    match outcome {
        Ok(UpdateOutcome::Updated) => {
            keep_transpile(filename, code, js).await;
            crate::vprintln!("[PLUGIN] Updated '{name}' from its source");
            crate::app_state::emit_ipc_event_with_args("jsrt.plugin_updated", &[url]);
            Pulled::Updated { hash, manifest }
        }
        Ok(UpdateOutcome::UpToDate) => Pulled::UpToDate { hash },
        Ok(UpdateOutcome::Renamed { stored }) => refused_as(
            hash,
            format!("The source renamed '{stored}' to '{name}': reinstall it"),
        ),
        Ok(UpdateOutcome::Gone) => Pulled::Gone,
        Ok(UpdateOutcome::MissingDependencies(missing)) => Pulled::Blocked {
            reason: format!("The new version needs: {}", missing.join(", ")),
        },
        // Retried later, not refused for this hash: an update of another plugin can break the cycle.
        Ok(UpdateOutcome::DependencyCycle(cycle)) => Pulled::Blocked {
            reason: format!("The new version is part of a dependency cycle: {cycle}"),
        },
        Ok(UpdateOutcome::Unverified(why)) | Err(why) => unavailable(why),
    }
}

/// Keeps the transpile of a version just stored, for the restart to skip the helper. A refused
/// version's transpile is never kept: the url has one kept file, and it would replace the one of
/// the version still running.
async fn keep_transpile(filename: String, code: String, js: String) {
    let kept = blocking(move || {
        crate::plugins::transpiled::TRANSPILE_CACHE
            .put(&filename, &code, &js)
            .map_err(|e| format!("Transpile of {filename} not kept: {e}"))
    })
    .await;
    if let Err(why) | Ok(Err(why)) = kept {
        crate::vprintln!("[PLUGIN] {why}");
    }
}

fn unavailable(reason: String) -> Pulled {
    Pulled::Unavailable { reason }
}

fn refused_as(hash: String, reason: String) -> Pulled {
    Pulled::Refused { hash, reason }
}

/// The version the source serves. A source that lost its `.json` is an error, not a plugin
/// without one: `fetch_plugin_data` would make up a manifest and drop the real one.
async fn fetch(url: &str, stored: &StoredPlugin) -> Result<PluginData, String> {
    let fetched = super::source::fetch_installed_version(url, stored).await?;
    if !fetched.manifest.replaces(&stored.manifest) {
        return Err("The source no longer serves the plugin's manifest".to_string());
    }
    Ok(fetched)
}

/// Puts the stored version in place of the plugin's live load, and says what became of it to the
/// page. `enabled` stays as the user set it unless the new code fails to prepare, which turns it
/// off as any failed load does; a load that times out is only stopped.
async fn restart_live(url: &str) -> Restarted {
    let url = url.to_string();
    super::jsrt::in_section(super::jsrt::Entry::Owed, move |pass| {
        let restarted = restart_in_section(pass, &url);
        // Inside the section: an enable taking the lock next must not be overtaken by this.
        announce(&url, &restarted);
        restarted
    })
    .await
    .unwrap_or_else(|e| Restarted::Stopped(e.to_string()))
}

/// Under the pass lock, where every writer of the flag and of the load waits: what is read here
/// holds to the end.
fn restart_in_section(pass: &PassGuard, url: &str) -> Restarted {
    // The load and the ticket in one look: the page this restarts in is the one that holds it.
    let Some((old, ticket)) = with_state(|state| {
        let ticket = state.ticket();
        state
            .plugin_manager
            .current_load_id(url)
            .map(|old| (old, ticket))
    })
    .flatten() else {
        return Restarted::NotLive;
    };
    let read = {
        let url = url.to_string();
        crate::state::db().call_plugins(move |pc| crate::plugins::store::stored(pc, &url))
    };
    let stored = match read {
        Ok(Some(stored)) => stored,
        Ok(None) => return Restarted::NotLive,
        Err(e) => return Restarted::Deferred(format!("DB error: {e}")),
    };
    let Ok(name) = crate::plugins::name::PluginName::parse(&stored.name) else {
        return Restarted::Deferred(format!("'{}' is not a plugin name", stored.name));
    };
    match restart_check(url, &name) {
        Ok(true) => {}
        Ok(false) => return Restarted::NotLive,
        Err(why) => return Restarted::Deferred(why),
    }
    // Before the old load goes: a refusal leaves it running.
    let admission = match super::admission::admit(pass, ticket) {
        Ok(admission) => admission,
        Err(closed) => return Restarted::Deferred(closed.reason().to_string()),
    };
    super::inject::undo_injection(url, old);
    let marked_before = with_state(|state| state.plugin_manager.last_marked(url)).flatten();
    let injected = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
        super::inject::inject_plugin(&admission, url, &name, &stored.code)
    }));
    let load_id = match injected {
        Ok(Ok(Injected::Started(load_id))) => load_id,
        // Not reached under the pass lock, with the old load retired just above: a load that is
        // running anyway keeps running, and the new version waits for the next launch.
        Ok(Ok(Injected::AlreadyLive)) => {
            return Restarted::Deferred("another load of it is running".to_string());
        }
        Ok(Err(failure)) => match failure.pass_duty() {
            // The plugin's own failure turns it off as a failed load does.
            PassDuty::Reconcile => {
                let urls = vec![url.to_string()];
                let reconciled = crate::state::db()
                    .call_plugins(move |pc| super::jsrt::turn_off_failed(pc, urls));
                return failed_restart(failure.reason(), reconciled.kept_on.is_empty());
            }
            // A machine's failure leaves the flag as the user set it.
            PassDuty::Keep => return Restarted::Stopped(failure.reason()),
            PassDuty::Abandon => return Restarted::SessionEnded,
        },
        // A panic past the mark leaves a load nothing watches: undone by the id this marked.
        Err(_) => {
            let marked = with_state(|state| state.plugin_manager.last_marked(url)).flatten();
            if let Some(load_id) = marked.filter(|id| Some(*id) != marked_before) {
                super::inject::undo_injection(url, load_id);
            }
            return Restarted::Stopped("The new version could not be started".to_string());
        }
    };
    crate::state::rt_handle().spawn(super::inject::watch_ack(url.to_string(), load_id, ticket));
    Restarted::Yes
}

/// A restart whose new code failed by itself is shown off once its flag is written off. When that
/// write fails it is shown stopped: a card shown off over an enabled row would stay wrong until the
/// next launch.
fn failed_restart(reason: String, written_off: bool) -> Restarted {
    if written_off {
        Restarted::Disabled(reason)
    } else {
        Restarted::Stopped(format!(
            "{reason}; its enabled flag could not be turned off"
        ))
    }
}

/// Tells the page of a restart that left the plugin off or stopped.
fn announce(url: &str, restarted: &Restarted) {
    let (event, why) = match restarted {
        Restarted::Disabled(why) => ("jsrt.plugin_failed", why),
        Restarted::Stopped(why) => ("jsrt.plugin_stopped", why),
        Restarted::Yes | Restarted::NotLive | Restarted::Deferred(_) | Restarted::SessionEnded => {
            return;
        }
    };
    let reason = format!("The plugin did not restart on its update: {why}");
    crate::app_state::emit_ipc_event_with_args(event, &[url, reason.as_str()]);
}

/// Whether the plugin may restart now: `Ok(false)` once the user turned it off, `Err` while
/// enabled plugins depend on it, which a disable refuses too, or while the flag cannot be read.
fn restart_check(url: &str, name: &crate::plugins::name::PluginName) -> Result<bool, String> {
    let (url, name) = (url.to_string(), name.to_string());
    crate::state::db().call_plugins(move |pc| {
        if !crate::plugins::store::is_enabled(pc, &url).map_err(|e| format!("DB error: {e}"))? {
            return Ok(false);
        }
        match crate::plugins::store::find_enabled_dependants(pc, &name)? {
            deps if deps.is_empty() => Ok(true),
            deps => Err(format!("enabled plugins depend on it: {}", deps.join(", "))),
        }
    })
}

async fn blocking<R: Send + 'static>(f: impl FnOnce() -> R + Send + 'static) -> Result<R, String> {
    tokio::task::spawn_blocking(f)
        .await
        .map_err(|e| format!("spawn_blocking failed: {e}"))
}

#[cfg(test)]
#[path = "../../../tests/unit/ipc/plugin/update.rs"]
mod tests;
