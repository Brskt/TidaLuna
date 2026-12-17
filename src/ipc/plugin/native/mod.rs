use super::trust_prompt::Prompts;
use super::uninstall::CleanupScope;
use super::{ipc_callback_err, ipc_callback_ok};
use crate::app_state::{IpcCallback, IpcMessage};
use crate::native_runtime::{Reach, Retired};
use crate::plugins::name::PluginName;
use crate::state::NATIVE_HOSTS;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};

mod gone;
mod grants;
mod register;

pub(super) use register::handle_register_native;

/// Network modules are granted as a group - one dialog covers all of them.
const NETWORK_MODULES: &[&str] = &[
    "net",
    "http",
    "https",
    "http2",
    "tls",
    "dns",
    "dns/promises",
];

/// The rows a trust dialog can show, each with the modules its answer covers, in display order. A
/// closed list: Bun's scan and its sentinel are both read through it, which keeps any name a
/// plugin wrote out of a dialog, a key and the table.
const TRUST_ROWS: &[(&str, &[&str])] = &[
    ("net", NETWORK_MODULES),
    ("fs", &["fs"]),
    ("os", &["os"]),
    ("dgram", &["dgram"]),
    ("diagnostics_channel", &["diagnostics_channel"]),
    ("worker_threads", &["worker_threads"]),
];

/// `fs/promises` answers with `fs`, as Bun's gate does.
fn fold_alias(name: &str) -> &str {
    if name == "fs/promises" { "fs" } else { name }
}

/// The module of `TRUST_ROWS` that `name` is, exactly.
fn trust_module(name: &str) -> Option<&'static str> {
    TRUST_ROWS
        .iter()
        .flat_map(|(_, modules)| modules.iter())
        .find(|module| **module == name)
        .copied()
}

/// The row that asks for `dependency`. Bun's sentinel and scan name a module without `node:` (a
/// `node:` name is no row here).
fn trust_row(dependency: &str) -> Option<&'static str> {
    let dependency = fold_alias(dependency);
    TRUST_ROWS
        .iter()
        .find(|(_, modules)| modules.contains(&dependency))
        .map(|(row, _)| *row)
}

/// The module a STORED refusal names, one `node:` stripped as Bun's `canonicalize` does: builds
/// before the closed vocabulary saved a sentinel's own spelling. Only for a refusal, which can only
/// narrow what Bun is handed; never for a sentinel or the scan.
fn refused_module(stored: &str) -> Option<&'static str> {
    trust_module(fold_alias(stored.strip_prefix("node:").unwrap_or(stored)))
}

/// The modules one answer to `row` decides.
fn row_modules(row: &str) -> &'static [&'static str] {
    TRUST_ROWS
        .iter()
        .find(|(name, _)| *name == row)
        .map_or(&[], |(_, modules)| *modules)
}

/// One refused module refuses its whole row, whatever its other modules stored: Bun honours grants
/// module by module, and a row an older build saved module by module can hold a refusal beside
/// grants. A row refused here is never asked again, so its answer cannot overwrite the refusal.
fn refuse_whole_rows(grants: &mut HashMap<String, bool>) {
    for (_, modules) in TRUST_ROWS {
        if modules.iter().any(|m| grants.get(*m) == Some(&false)) {
            for module in *modules {
                grants.insert((*module).to_string(), false);
            }
        }
    }
}

/// Pending trust prompts: one per "module::rows" and load of the plugin. Concurrent register calls
/// of one load that ask the same rows share a single dialog.
static PENDING_TRUST: LazyLock<Prompts> = LazyLock::new(Prompts::default);

/// Every native module this process holds or is acquiring, keyed by module name.
///
/// One ledger under one lock: splitting settled and in-flight state let a registration settle between
/// the two reads and pass the bound, let concurrent attempts on one module retire each other, and
/// double-counted a re-registration into a spurious 403. Keying by module makes counting a scan of
/// distinct entries: none of the three is expressible.
static NATIVE_MODULES: LazyLock<Mutex<HashMap<String, ModuleEntry>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

/// Hands each ledger entry an identity of its own. The entry is keyed by module name, and a name
/// outlives an uninstall: a reinstall of the same plugin makes an entry under the same key, which an
/// attempt admitted before the uninstall must not mistake for its own.
static NEXT_ENTRY_EPOCH: AtomicU64 = AtomicU64::new(1);

struct ModuleEntry {
    /// Which incarnation of the entry this is. Never reused, unlike the module name.
    epoch: u64,
    /// The plugin this module belongs to, as admitted at reservation.
    owner: PluginName,
    /// Attempts in flight for this module. The entry outlives every one of them; no attempt can
    /// retire a module another is still acquiring.
    in_flight: usize,
    /// The channel once Bun has answered, `None` while the module is only being acquired.
    channel: Option<Channel>,
    /// The process that was sent this module's code. Leaving the ledger with it set takes the module
    /// down there too; nothing else would reach or unload it.
    loaded: Option<Reach>,
}

impl ModuleEntry {
    fn fresh(owner: PluginName) -> Self {
        Self {
            epoch: NEXT_ENTRY_EPOCH.fetch_add(1, Ordering::Relaxed),
            owner,
            in_flight: 0,
            channel: None,
            loaded: None,
        }
    }
}

struct Channel {
    /// The token that reaches this module. The channel used to be `__LunaNative.{name}`, derivable
    /// from the module name, and the call path checks no ownership. Rust returns the channel as the
    /// register result. Plugin code never sees the difference.
    token: String,
    code_hash: String,
    /// Calls on this channel awaiting Bun. Counted here, not on the entry: new code replaces the
    /// channel under the same entry, and an old call finishing must not free a slot of the new
    /// channel.
    calls: usize,
}

/// `None` if the RNG is unavailable: fail closed rather than fall back to a guessable channel.
///
/// Same name and hash reuses the token. Trust is keyed by `code_hash`, and minting a fresh one
/// evicted a concurrent caller's. Different code replaces it, since Bun's `modules[name]` is one
/// mutable slot with no caller identity of its own.
fn channel_token(entry: &mut ModuleEntry, code_hash: &str) -> Option<String> {
    if let Some(channel) = entry.channel.as_ref().filter(|c| c.code_hash == code_hash) {
        return Some(channel.token.clone());
    }
    let token = crate::plugins::manager::random_capability()?;
    entry.channel = Some(Channel {
        token: token.clone(),
        code_hash: code_hash.to_string(),
        calls: 0,
    });
    Some(token)
}

/// Distinct modules one plugin may hold at once. The name is caller-chosen and every registration
/// also loads a module into the Bun child; without a bound, one plugin grows both this ledger and
/// that child without limit. A plugin ships a fixed, tiny set of `.native.ts` files.
const MAX_MODULES_PER_PLUGIN: usize = 8;

/// A policy value; it also bounds the trust writes one click queues, one per attempt waiting on
/// the dialog. While that many attempts wait on an open dialog, a further attempt on the module is
/// refused until the user answers or closes it.
const MAX_ATTEMPTS_PER_MODULE: usize = 8;

fn admits_attempt(in_flight: usize) -> bool {
    in_flight < MAX_ATTEMPTS_PER_MODULE
}

/// Why `reserve` gave no slot: two bounds, each worded for its own refusal.
#[derive(Debug)]
enum ReserveRefused {
    /// The plugin holds [`MAX_MODULES_PER_PLUGIN`] other modules.
    ModuleBound,
    /// This module has [`MAX_ATTEMPTS_PER_MODULE`] attempts in flight.
    AttemptBound,
}

/// One attempt's claim on a module, held from dispatch until it settles. Released by `Drop`. No exit
/// path (Bun error, denied trust, dropped response channel) can leak one.
struct PendingRegistration {
    module: String,
    /// The ledger entry this attempt reserved. A reinstall's entry under the same name is
    /// another one.
    epoch: u64,
    owner: PluginName,
}

impl PendingRegistration {
    /// Claim `name` for this attempt, or say which bound refuses it. A module already held needs no
    /// new slot, only an attempt under its own bound; a new module counts against the module bound.
    /// One lock for the whole decision leaves nothing to settle underneath.
    fn reserve(name: &str, owner: &PluginName) -> Result<Self, ReserveRefused> {
        let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        match modules.get(name) {
            Some(entry) if !admits_attempt(entry.in_flight) => {
                return Err(ReserveRefused::AttemptBound);
            }
            Some(_) => {}
            None if !admits_new_module(modules.keys().map(String::as_str), owner) => {
                return Err(ReserveRefused::ModuleBound);
            }
            None => {}
        }
        let entry = modules
            .entry(name.to_string())
            .or_insert_with(|| ModuleEntry::fresh(owner.clone()));
        entry.in_flight += 1;
        Ok(Self {
            module: name.to_string(),
            epoch: entry.epoch,
            owner: owner.clone(),
        })
    }

    /// The module this attempt is for. The attempt reads its name from here rather than keeping a
    /// second copy: one owner, and nothing can drift between them.
    fn module(&self) -> &str {
        &self.module
    }

    /// Run `act` under the ledger's lock, only while this attempt's entry is still the ledger's. An
    /// uninstall removes the entry and stops the plugin's processes under that lock. What `act`
    /// starts or sends lands ahead of the stop or is refused, never after it.
    fn while_current<T>(
        &self,
        act: impl FnOnce(&mut ModuleEntry) -> Result<T, String>,
    ) -> Result<T, String> {
        let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        let entry = modules
            .get_mut(&self.module)
            .filter(|entry| entry.epoch == self.epoch)
            .ok_or_else(|| "registerNative: the plugin was uninstalled".to_string())?;
        act(entry)
    }

    /// Sends the module's code to the process of `reach`. A module an earlier attempt loaded in the
    /// other one is unloaded there, where no channel reaches it any more.
    fn send_if_current<T>(
        &self,
        reach: Reach,
        send: impl FnOnce() -> Result<T, String>,
    ) -> Result<T, String> {
        self.while_current(|entry| {
            let sent = send()?;
            if let Some(left) = entry.loaded.replace(reach).filter(|left| *left != reach) {
                unload_in_child(&self.owner, left, &self.module);
            }
            Ok(sent)
        })
    }

    /// The channel token of this attempt's module, minted only while the entry is still the one it
    /// reserved: an uninstall or a reinstall between the check of the load and here took it, and a
    /// token put back would reach a module Bun already unloaded, or the reinstall's own.
    fn mint(&self, code_hash: &str) -> Result<String, String> {
        self.while_current(|entry| {
            channel_token(entry, code_hash).ok_or_else(|| "RNG unavailable".to_string())
        })
    }
}

impl Drop for PendingRegistration {
    fn drop(&mut self) {
        let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        // Under the lock, as a clear does: a later register lands behind the stop or unload below.
        let released = release(&mut modules, &self.module, self.epoch, &self.owner);
        if released.owner_left {
            NATIVE_HOSTS.stop(&self.owner, Retired::Left);
        } else if let Some(reach) = released.unload {
            unload_in_child(&self.owner, reach, &self.module);
        }
    }
}

struct Released {
    /// The entry left with this process holding its code: the caller unloads it there.
    unload: Option<Reach>,
    /// The owner holds no entry any more: its processes have nothing left to run.
    owner_left: bool,
}

/// Settle one attempt on `module`. An attempt that never produced a channel leaves nothing behind:
/// the slot goes back with the last one. Pure over the map it is given.
fn release(
    modules: &mut HashMap<String, ModuleEntry>,
    module: &str,
    epoch: u64,
    owner: &PluginName,
) -> Released {
    let owner_left = |modules: &HashMap<String, ModuleEntry>| {
        !modules.keys().any(|m| module_belongs_to(m, owner))
    };
    // An entry that is gone, or is another incarnation's, is not this attempt's to settle: an
    // uninstall cleared it while the attempt was in flight, and a reinstall may have made a new
    // one whose own attempts would otherwise be miscounted here.
    let Some(entry) = modules.get_mut(module).filter(|entry| entry.epoch == epoch) else {
        return Released {
            unload: None,
            owner_left: owner_left(modules),
        };
    };
    entry.in_flight = entry.in_flight.saturating_sub(1);
    let unload = if entry.in_flight > 0 || entry.channel.is_some() {
        None
    } else {
        modules.remove(module).and_then(|entry| entry.loaded)
    };
    Released {
        unload,
        owner_left: owner_left(modules),
    }
}

/// Has this plugin room for one more distinct module? Counts the ledger's own entries, unique by
/// construction: no module is counted twice however many attempts it has in flight. Refuses rather
/// than evicting the oldest: an evicted token unreaches a module but does not unload it from Bun;
/// eviction would bound this ledger while the child kept growing. Pure, and testable off the
/// process-global the other tests share.
fn admits_new_module<'a>(held: impl Iterator<Item = &'a str>, owner: &PluginName) -> bool {
    held.filter(|module| module_belongs_to(module, owner))
        .count()
        < MAX_MODULES_PER_PLUGIN
}

/// A call holds a waiter until Bun answers; a call whose export never settles holds it until the
/// process ends. The bound caps that memory but frees none.
const MAX_CALLS_PER_MODULE: usize = 64;

fn admits_call(held: usize) -> bool {
    held < MAX_CALLS_PER_MODULE
}

#[derive(Debug)]
enum Refused {
    UnknownChannel,
    TooManyCalls,
}

/// One call's hold on its channel, from the token's resolution until Bun answers. Released by
/// `Drop` only on the channel it was taken on.
struct CallSlot {
    module: String,
    owner: PluginName,
    /// The process that runs the module.
    reach: Reach,
    epoch: u64,
    token: String,
}

impl CallSlot {
    /// Resolves the token and takes a slot under one lock. A bare `__LunaNative.` gives an empty
    /// token, which never resolves. Scans the ledger rather than keeping a second index in step:
    /// it holds at most `MAX_MODULES_PER_PLUGIN` per plugin.
    fn begin(token: &str) -> Result<Self, Refused> {
        if token.is_empty() {
            return Err(Refused::UnknownChannel);
        }
        let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        let (module, epoch, owner, reach, channel) = modules
            .iter_mut()
            .find_map(|(module, entry)| {
                let channel = entry.channel.as_mut().filter(|c| c.token == token)?;
                let reach = entry.loaded?;
                Some((module, entry.epoch, entry.owner.clone(), reach, channel))
            })
            .ok_or(Refused::UnknownChannel)?;
        if !admits_call(channel.calls) {
            return Err(Refused::TooManyCalls);
        }
        channel.calls += 1;
        Ok(Self {
            module: module.clone(),
            owner,
            reach,
            epoch,
            token: token.to_string(),
        })
    }
}

impl Drop for CallSlot {
    fn drop(&mut self) {
        let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(channel) = modules
            .get_mut(&self.module)
            .filter(|entry| entry.epoch == self.epoch)
            .and_then(|entry| entry.channel.as_mut())
            .filter(|channel| channel.token == self.token)
        {
            channel.calls = channel.calls.saturating_sub(1);
        }
    }
}

/// The module a pending-trust key is for. Keys are "module::rows", and rows come from
/// `TRUST_ROWS`, which hold no "::".
fn pending_trust_module(key: &str) -> &str {
    key.rsplit_once("::").map_or(key, |(module, _)| module)
}

/// Abandon the pending prompts of an uninstall or a reinstall. The waiters learn it was the system,
/// not the user.
fn clear_pending_trust(scope: &CleanupScope) {
    match scope {
        CleanupScope::All => PENDING_TRUST.abandon_where(|_| true),
        CleanupScope::Plugin(owner) => {
            PENDING_TRUST.abandon_where(|key| module_belongs_to(pending_trust_module(key), owner))
        }
    }
}

/// An install's, a reinstall's or an uninstall's reset, run on the actor: the open prompts first,
/// which shuts the gate of an answer still on its way, then the rows. An answer written before it
/// is cleared; one after it writes nothing.
pub(super) fn reset_trust(
    sc: &mut rusqlite::Connection,
    plugin: &PluginName,
) -> rusqlite::Result<()> {
    clear_pending_trust(&CleanupScope::Plugin(plugin.clone()));
    crate::native_runtime::trust::clear_trust_by_plugin(sc, plugin)
}

/// An uninstall's reset, run on the actor once the loads are gone: the open prompts first, then the
/// rows, as `reset_trust` does. A load still running could ask again after an earlier clear.
pub(super) fn forget_trust(
    sc: &mut rusqlite::Connection,
    scope: &CleanupScope,
) -> rusqlite::Result<()> {
    match scope {
        CleanupScope::All => {
            clear_pending_trust(scope);
            crate::native_runtime::trust::clear_all_trust(sc)
        }
        CleanupScope::Plugin(plugin) => reset_trust(sc, plugin),
    }
}

/// Abandon the pending prompts of one module, once its registration has settled.
fn clear_pending_trust_for_module(module: &str) {
    PENDING_TRUST.abandon_where(|key| pending_trust_module(key) == module);
}

/// The answer to an attempt whose trust prompt the system dropped. Nobody decided; nothing was
/// recorded and the next attempt asks again.
fn prompt_ended_unanswered(callback: &IpcCallback, module: &str, dependency: &str) {
    ipc_callback_err(
        callback,
        403,
        &format!("Access to module '{dependency}' for '{module}' ended without an answer"),
    );
}

/// Drop a plugin's channel tokens on uninstall: a leftover renderer closure would keep invoking
/// exports whose grants were just withdrawn. Not on disable, where the cleanup handler still runs.
/// Also ends the plugin's processes, or its modules would live on (ordering: `while_current`).
pub(super) fn clear_native_channels(scope: &CleanupScope) {
    let mut modules = NATIVE_MODULES.lock().unwrap_or_else(|e| e.into_inner());
    remove_scope(&mut modules, scope);
    match scope {
        CleanupScope::All => NATIVE_HOSTS.stop_all(Retired::Left),
        CleanupScope::Plugin(owner) => NATIVE_HOSTS.stop(owner, Retired::Left),
    }
}

/// Take the scope's entries out of the ledger, in-flight ones included, and name them. Pure over
/// the map it is given.
fn remove_scope(modules: &mut HashMap<String, ModuleEntry>, scope: &CleanupScope) -> Vec<String> {
    match scope {
        CleanupScope::All => modules.drain().map(|(module, _)| module).collect(),
        CleanupScope::Plugin(owner) => {
            let gone: Vec<String> = modules
                .keys()
                .filter(|module| module_belongs_to(module, owner))
                .cloned()
                .collect();
            for module in &gone {
                modules.remove(module);
            }
            gone
        }
    }
}

/// Ask one process of the owner to unload one module. Nothing awaits the answer, the ledger no
/// longer placing the module there.
fn unload_in_child(owner: &PluginName, reach: Reach, module: &str) {
    if let Err(e) = NATIVE_HOSTS.send(
        owner,
        reach,
        serde_json::json!({ "type": "cleanup", "name": module }),
    ) {
        crate::verr!("[NATIVE] Could not unload '{module}' from Bun: {e}");
    }
}

/// A plugin owns its bare-named entry module and every "{plugin}/{file}" one. No owner reaches
/// every module: an uninstall of everything is `CleanupScope::All`, never a name.
fn module_belongs_to(module: &str, owner: &PluginName) -> bool {
    // The separator stops "foo" matching "foobar". Split rather than formatted: this runs once per
    // held module on every registration and every uninstall.
    module
        .strip_prefix(owner.as_str())
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

/// The folder holding one data dir per native plugin, which the install guard leaves writable.
pub(crate) fn native_data_dirs() -> std::path::PathBuf {
    crate::state::cache_data_dir().join("native")
}

/// Remove what Windows keeps of the containers of an uninstall's plugins. Their data stays, as on
/// the other systems.
#[cfg(windows)]
pub(super) fn forget_containers(scope: &CleanupScope) {
    let root = native_data_dirs();
    let folders = match scope {
        CleanupScope::Plugin(owner) => vec![owner.data_dir_under(&root)],
        CleanupScope::All => subfolders(&root)
            .into_iter()
            .flat_map(|dir| {
                // `@scope` holds one folder per plugin.
                let scoped = dir
                    .file_name()
                    .is_some_and(|name| name.as_encoded_bytes().starts_with(b"@"));
                if scoped { subfolders(&dir) } else { vec![dir] }
            })
            .collect(),
    };
    for folder in folders {
        if let Err(e) = crate::native_runtime::forget(&folder) {
            crate::verr!(
                "[NATIVE] Could not remove the container of {}: {e}",
                folder.display()
            );
        }
    }
}

/// Empty for a folder that is not there (no plugin ever ran).
#[cfg(windows)]
fn subfolders(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Vec::new();
    };
    entries.flatten().map(|entry| entry.path()).collect()
}

/// Handle `__LunaNative.{name}` IPC calls to a registered native module.
pub(super) fn handle_native_call(msg: &IpcMessage, callback: IpcCallback) {
    // The channel carries the token Rust issued at registration, not the module name: a
    // plugin cannot reach a module it did not register by naming it.
    let token = msg.channel.strip_prefix("__LunaNative.").unwrap_or("");
    let slot = match CallSlot::begin(token) {
        Ok(slot) => slot,
        Err(Refused::UnknownChannel) => {
            // Gated, and without the token: the caller is told, and the token must not reach the
            // log.
            crate::vprintln!("[NATIVE] Refused a call on an unissued channel");
            ipc_callback_err(&callback, 403, "unknown native channel");
            return;
        }
        Err(Refused::TooManyCalls) => {
            crate::vprintln!("[NATIVE] Refused a call: {MAX_CALLS_PER_MODULE} already in flight");
            ipc_callback_err(&callback, 503, "too many native calls in flight");
            return;
        }
    };
    let export_name = msg.arg(0).to_string();
    let call_args: Vec<serde_json::Value> = msg.args.iter().skip(1).cloned().collect();

    let cmd = serde_json::json!({
        "type": "call",
        "name": slot.module,
        "fn": export_name,
        "args": call_args,
    });
    let rx = match NATIVE_HOSTS.send(&slot.owner, slot.reach, cmd) {
        Ok(rx) => rx,
        Err(e) => {
            ipc_callback_err(&callback, 500, &e);
            return;
        }
    };
    crate::state::rt_handle().spawn(async move {
        let answer = rx.await;
        // Held until Bun answers or its process ends.
        drop(slot);
        match answer {
            Ok(Ok(mut response)) => {
                let val = response
                    .get_mut("result")
                    .map(serde_json::Value::take)
                    .unwrap_or(serde_json::Value::Null);
                ipc_callback_ok(&callback, &val.to_string());
            }
            Ok(Err(e)) => ipc_callback_err(&callback, 500, &e),
            Err(_) => ipc_callback_err(&callback, 500, "Bun response channel dropped"),
        }
    });
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/native.rs"]
mod tests;
