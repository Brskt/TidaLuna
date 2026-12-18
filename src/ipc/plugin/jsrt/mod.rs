use super::admission::{Admission, Closed};
use super::{ipc_callback_err, ipc_callback_ok};
use crate::app_state::{IpcCallback, IpcMessage, Ticket, emit_ipc_event_with_args, with_state};
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};

mod gate;
mod session;

use session::{handle_session_clear, handle_session_hard_reset};

pub(super) use gate::{handle_jsrt_load_plugins, session_for_plugins};
pub(crate) use session::settle_ended_session;

/// Multi-pass plugin loading with dependency ordering and startup reconciliation.
/// Used by both the fire-and-forget path and the request-response handler.
///
/// Runs off the CEF UI thread, one pass at a time, under the ticket it was dispatched with. It
/// re-reads that ticket before touching each plugin: a logout or a reload runs on the UI thread
/// and cannot stop this pass. The pass has to notice and stop itself.
pub(super) fn do_load_plugins_inline(pass: &PassGuard, ticket: Ticket) {
    // Before any row is read, plugins or not.
    let admission = match super::admission::admit(pass, ticket) {
        Ok(admission) => admission,
        Err(Closed::Stale) => {
            crate::vprintln!("[PLUGIN] Load pass dropped: the page or session changed");
            return;
        }
        Err(closed) => {
            crate::verr!("[PLUGIN] Load pass did not run: {}", closed.reason());
            stop_all(ticket, &format!("Not loaded: {}", closed.reason()));
            return;
        }
    };
    let db = crate::state::db();

    // 1. Dedup same-name plugins (legacy/corruption cleanup)
    let deduped = db.call_plugins(crate::plugins::store::dedup_same_name);
    for (url, name) in &deduped {
        crate::vprintln!("[PLUGIN] Startup dedup: removed '{name}' ({url})");
    }

    // 2. Collect all enabled plugins with code + manifest, less those whose store move waits
    // for the user's answer
    let enabled = match db.call_plugins(crate::plugins::store::collect_enabled_code) {
        Ok(enabled) => enabled,
        Err(e) => {
            crate::verr!("[PLUGIN] Load pass could not read the enabled plugins: {e}");
            stop_all(ticket, "Not loaded: the plugin list could not be read");
            return;
        }
    };
    let (held, rows) = super::store_move::hold_back(enabled);
    let outcome = run_pass(&admission, rows, HashSet::new(), &held, &HashSet::new());
    // Still under the pass lock: a store move's answer sees either a pass that has not read
    // its rows yet or one that is done and recorded.
    with_state(|state| {
        if state.ticket() == ticket {
            match outcome {
                PassOutcome::Completed(_) => state.page.mark_loaded(ticket),
                PassOutcome::HelperFailed(_) => state.page.mark_incomplete(ticket),
                PassOutcome::Abandoned => {}
            }
        }
    });
    // Under the pass lock, which every install, uninstall and store move waits on.
    crate::plugins::transpiled::sweep_once();
}

/// A pass that could not run leaves every enabled plugin off this page, flag kept: each card is
/// told, and the page no longer counts as loaded. Best effort: the rows are read again here, and a
/// plugin whose own row refuses it already shows why.
fn stop_all(ticket: Ticket, reason: &str) {
    match crate::state::db().call_plugins(crate::plugins::store::collect_enabled_code) {
        Ok(rows) => announce_stopped(
            ticket,
            rows.plugins
                .into_iter()
                .filter(|p| crate::plugins::store::load_refusal(&p.name, &p.manifest).is_none())
                .map(|p| p.url)
                .chain(rows.unreadable.into_iter().map(|p| p.url))
                .map(|url| (url, reason.to_string()))
                .collect(),
        ),
        Err(e) => crate::verr!("[PLUGIN] Cannot tell the page which plugins stay off: {e}"),
    }
    with_state(|state| {
        if state.ticket() == ticket {
            state.page.mark_incomplete(ticket);
        }
    });
}

/// Tells the page which plugins stay enabled but not running, flag untouched. Skips a replaced page
/// and any url that has a load, whichever path named it.
pub(super) fn announce_stopped(ticket: Ticket, plugins: Vec<(String, String)>) {
    let stopped = with_state(|state| {
        (state.ticket() == ticket).then(|| {
            plugins
                .into_iter()
                .filter(|(url, _)| state.plugin_manager.current_load_id(url).is_none())
                .collect::<Vec<_>>()
        })
    })
    .flatten()
    .unwrap_or_default();
    for (url, reason) in stopped {
        emit_ipc_event_with_args("jsrt.plugin_stopped", &[url.as_str(), reason.as_str()]);
    }
}

/// The plugins a pass could not resolve, split by what they are owed.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Unresolved {
    /// Stranded by a plugin's own failure: turned off.
    pub(super) failed: Vec<String>,
    /// Stranded once this machine failed to prepare a plugin: flag kept, the page told.
    pub(super) stopped: Vec<String>,
    /// Stranded behind a plugin kept on without running: flag kept, the page told.
    pub(super) blocked: Vec<String>,
}

/// Splits the plugins left with unresolved dependencies. Neither a machine's failure nor a
/// dependency kept on without running says anything about the plugins behind it. One waiting on a
/// store move's answer is in no list, since the answer loads it.
pub(super) fn settle_unresolved(
    unresolved: Vec<String>,
    waiting: &HashMap<String, String>,
    blocked: &HashMap<String, String>,
    helper_failed: bool,
) -> Unresolved {
    let mut settled = Unresolved::default();
    for url in unresolved {
        if waiting.contains_key(&url) {
            continue;
        }
        if blocked.contains_key(&url) {
            settled.blocked.push(url);
        } else if helper_failed {
            settled.stopped.push(url);
        } else {
            settled.failed.push(url);
        }
    }
    settled
}

/// What turning off the plugins that failed to load left on disk.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct Reconciled {
    /// Their flag written off.
    pub(super) off: Vec<String>,
    /// Still enabled on disk: the write failed. Not running either, which the page must be told.
    pub(super) kept_on: Vec<String>,
}

/// Turns off each plugin that failed to load. The ones whose flag could not be written share one
/// line, not one each: past the error budget, a line is dropped for good.
pub(super) fn turn_off_failed(pc: &mut rusqlite::Connection, urls: Vec<String>) -> Reconciled {
    let mut reconciled = Reconciled::default();
    let mut first_error = None;
    for url in urls {
        match crate::plugins::store::disable_failed(pc, &url) {
            Ok(()) => reconciled.off.push(url),
            Err(e) => {
                if first_error.is_none() {
                    first_error = Some(e);
                }
                reconciled.kept_on.push(url);
            }
        }
    }
    if let Some(e) = first_error {
        // Debug-quoted: each url comes from the plugin's own row.
        crate::verr!(
            "[PLUGIN] Could not turn off after a failed load: {}: {e}",
            debug_list(&reconciled.kept_on)
        );
    }
    reconciled
}

/// Logs in one line the plugins whose start this pass could not record. Called on every way out
/// of the pass, an abandoned one included: the failed write is this machine's, whatever page
/// comes next.
fn report_unrecorded(error: Option<rusqlite::Error>, urls: &[String]) {
    if let Some(e) = error {
        crate::verr!(
            "[PLUGIN] Could not record the start of {}: {e}",
            debug_list(urls)
        );
    }
}

fn debug_list(urls: &[String]) -> String {
    urls.iter()
        .map(|url| format!("{url:?}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// How a load pass ended.
pub(super) enum PassOutcome {
    /// Every plugin was tried; these urls failed and were turned off.
    Completed(Vec<String>),
    /// The machine could not prepare every plugin: these urls failed and were turned off; the ones
    /// it could not prepare and their dependents stay on, and the page is told.
    HelperFailed(Vec<String>),
    /// The session or the page changed or closed under the pass.
    Abandoned,
}

impl PassOutcome {
    pub(super) fn failed(self) -> Vec<String> {
        match self {
            PassOutcome::Completed(failed) | PassOutcome::HelperFailed(failed) => failed,
            PassOutcome::Abandoned => Vec::new(),
        }
    }
}

/// Who asks for the pass lock. Named at every call, never defaulted: a page's call can be turned
/// away, work the app owes itself cannot.
pub(super) enum Entry {
    /// A page's enable, disable, unload or uninstall: refused once [`MAX_QUEUED_PAGE_CALLS`] wait.
    Page,
    /// Work the app owes itself (a load pass, an install the user agreed to, a store move, a
    /// restart, an ack timeout, a process that died): it always waits its turn.
    Owed,
}

/// Why a section's closure did not run to its end.
#[derive(Debug)]
pub(super) enum NotRun {
    /// Too many page calls wait already.
    Busy,
    /// The closure was lost: it panicked on the blocking pool, or the runtime shut down around it.
    /// A closed pass lock lands here too, though nothing closes it.
    Lost(String),
}

impl NotRun {
    pub(super) fn status(&self) -> i32 {
        match self {
            NotRun::Busy => 503,
            NotRun::Lost(_) => 500,
        }
    }
}

impl std::fmt::Display for NotRun {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            NotRun::Busy => f.write_str("Plugin lifecycle is busy"),
            NotRun::Lost(why) => f.write_str(why),
        }
    }
}

/// Page calls that may wait for the pass lock at once. The page sends its lifecycle calls one at a
/// time; a burst past this is a plugin's, refused rather than queued without end.
const MAX_QUEUED_PAGE_CALLS: usize = 64;

fn admits_page(waiting: usize) -> bool {
    waiting < MAX_QUEUED_PAGE_CALLS
}

/// The pass lock, held by every writer of a plugin's row or live load but the UI thread's sweeps:
/// two of them interleaved act on what the other changed. Given in arrival order, and awaited
/// without a thread: callers parked on the shared blocking pool starved the rest of the app.
struct Section {
    turn: tokio::sync::Semaphore,
    /// Callers waiting for the turn, the holder not counted.
    waiting: AtomicUsize,
}

/// A place in the section's queue, given back however the wait ends.
struct Queued<'a>(&'a AtomicUsize);

impl Drop for Queued<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::Relaxed);
    }
}

impl Section {
    const fn new() -> Self {
        Self {
            turn: tokio::sync::Semaphore::const_new(1),
            waiting: AtomicUsize::new(0),
        }
    }

    /// A place in the queue, or [`NotRun::Busy`] for a page's call when the queue is full. Every
    /// waiter counts: work owed to the app fills the queue for pages, never the other way.
    fn queue(&self, entry: Entry) -> Result<Queued<'_>, NotRun> {
        match entry {
            Entry::Owed => {
                self.waiting.fetch_add(1, Ordering::Relaxed);
            }
            Entry::Page => {
                self.waiting
                    .try_update(Ordering::Relaxed, Ordering::Relaxed, |n| {
                        admits_page(n).then_some(n + 1)
                    })
                    .map_err(|_| NotRun::Busy)?;
            }
        }
        Ok(Queued(&self.waiting))
    }

    async fn enter(&self, entry: Entry) -> Result<tokio::sync::SemaphorePermit<'_>, NotRun> {
        let _queued = self.queue(entry)?;
        self.turn
            .acquire()
            .await
            .map_err(|e| NotRun::Lost(e.to_string()))
    }
}

static PASS: Section = Section::new();

/// Answers a page's lifecycle call with what its section said, or why the section did not run.
pub(super) fn answer_page_call(callback: &IpcCallback, done: Result<Result<(), String>, NotRun>) {
    match done {
        Ok(Ok(())) => ipc_callback_ok(callback, "true"),
        Ok(Err(e)) => ipc_callback_err(callback, 500, &e),
        Err(not_run) => ipc_callback_err(callback, not_run.status(), &not_run.to_string()),
    }
}

/// Proof the pass lock is held; only [`in_section`] makes one.
pub(super) struct PassGuard(());

/// Runs `f` on the blocking pool under the pass lock, once it is this caller's turn. Not reentrant:
/// a section that blocks on another section's result waits on itself.
pub(super) async fn in_section<R: Send + 'static>(
    entry: Entry,
    f: impl FnOnce(&PassGuard) -> R + Send + 'static,
) -> Result<R, NotRun> {
    let turn = PASS.enter(entry).await?;
    tokio::task::spawn_blocking(move || {
        let _turn = turn;
        f(&PassGuard(()))
    })
    .await
    .map_err(|e| NotRun::Lost(format!("spawn_blocking failed: {e}")))
}

/// Loads `rows` in dependency order, `loaded_names` counting as loaded already, and answers how it
/// ended with the urls it gave up on and disabled. `held` names the plugins waiting on a store
/// move: a plugin depending on one waits with it instead of failing. One whose missing dependencies
/// are all in `not_running`, unreadable, or kept on behind those stays on and is told.
pub(super) fn run_pass(
    admission: &Admission,
    rows: crate::plugins::store::EnabledRows,
    mut loaded_names: HashSet<String>,
    held: &HashSet<String>,
    not_running: &HashSet<String>,
) -> PassOutcome {
    let ticket = admission.ticket();
    let db = crate::state::db();
    let mut failed_urls = Vec::new();
    let mut helper_failed = false;
    // Plugins started whose start could not be recorded. The machine failed, not the plugin: the
    // flag stays on.
    let mut unrecorded = Vec::new();
    let mut unrecorded_error = None;
    // Left on and not running, with the reason each card shows.
    let mut stopped: Vec<(String, String)> = Vec::new();

    // An unreadable row says nothing about the plugin (kept on, its refusal judged once it reads
    // again). One may run already, started by an enable or an earlier pass of this page.
    let mut idle = not_running.clone();
    let mut unreadable = Vec::new();
    for p in rows.unreadable {
        unreadable.push(format!("{:?} ({})", p.url, p.why));
        if super::store_move::is_unloaded(&p.url) {
            stopped.push((
                p.url,
                "Not loaded: its stored data could not be read".to_string(),
            ));
            idle.insert(p.name);
        } else {
            loaded_names.insert(p.name);
        }
    }
    if !unreadable.is_empty() {
        // Not gated: the user's plugin stays off this page. Debug-quoted, the url is the row's own.
        crate::verr!(
            "[PLUGIN] Stored manifest or code unreadable: {}",
            unreadable.join(", ")
        );
    }
    let mut remaining = rows.plugins;

    // 3. Multi-pass: load plugins whose deps are satisfied
    let mut dispatched_snapshot: Vec<(String, u64)> = Vec::new(); // (url, load_id) for timeout

    loop {
        let mut progress = false;
        let mut still_remaining = Vec::new();

        for p in remaining {
            // Checked per plugin, not once per pass: `retire_all_loaded` sweeps the manager
            // on the UI thread and has no way to interrupt this loop. Injecting after that sweep
            // would resurrect a plugin into a session or page that is gone, with nothing left
            // behind to unload it again.
            if with_state(|state| state.ticket()) != Some(ticket) {
                crate::vprintln!("[PLUGIN] Load pass abandoned: the page or session changed");
                report_unrecorded(unrecorded_error, &unrecorded);
                return PassOutcome::Abandoned;
            }
            // Checked here rather than when the row is read: that read skips a row it cannot
            // decode without a word, and a refused name has to reach the reconciliation below.
            let name = match crate::plugins::name::PluginName::parse(&p.name) {
                Ok(name) => name,
                Err(refused) => {
                    crate::vprintln!("[PLUGIN] Skipping {}: {refused}", p.url);
                    failed_urls.push(p.url);
                    continue;
                }
            };
            match crate::plugins::store::parse_luna_meta(&p.manifest) {
                Err(msg) => {
                    crate::vprintln!("[PLUGIN] Skipping '{}': invalid manifest: {msg}", p.name);
                    failed_urls.push(p.url);
                }
                Ok(meta) => {
                    let deps = meta
                        .as_ref()
                        .map(|m| &m.dependencies[..])
                        .unwrap_or_default();
                    let deps_satisfied = deps.iter().all(|d| loaded_names.contains(&d.name));

                    if deps_satisfied {
                        // No failing outcome leaves a load of this attempt registered. What is
                        // left is this pass's own due: a session that ended under an injection
                        // is no failed plugin, and reconciling it would disable a working one.
                        match super::inject::inject_plugin(admission, &p.url, &name, &p.code) {
                            // Its own load set the flag and is watched already.
                            Ok(super::inject::Injected::AlreadyLive) => {
                                loaded_names.insert(p.name);
                                progress = true;
                            }
                            Ok(super::inject::Injected::Started(load_id)) => {
                                // Critical: persist ever_dispatched flag
                                let url_flag = p.url.clone();
                                let flag_ok = db.call_plugins(move |pc| {
                                    crate::plugins::store::mark_ever_dispatched(pc, &url_flag)
                                });
                                match flag_ok {
                                    Ok(()) => {
                                        dispatched_snapshot.push((p.url.clone(), load_id));
                                        loaded_names.insert(p.name);
                                        progress = true;
                                    }
                                    // The load is undone: the cleanup guard reads the flag. The
                                    // failure was this machine's and says nothing about the plugin.
                                    Err(e) => {
                                        super::inject::undo_injection(&p.url, load_id);
                                        helper_failed = true;
                                        if unrecorded_error.is_none() {
                                            unrecorded_error = Some(e);
                                        }
                                        unrecorded.push(p.url.clone());
                                        stopped.push((
                                            p.url,
                                            "Not loaded: its start could not be recorded"
                                                .to_string(),
                                        ));
                                    }
                                }
                            }
                            Err(failure) => match failure.pass_duty() {
                                super::inject::PassDuty::Reconcile => failed_urls.push(p.url),
                                super::inject::PassDuty::Keep => {
                                    helper_failed = true;
                                    stopped
                                        .push((p.url, format!("Not loaded: {}", failure.reason())));
                                }
                                super::inject::PassDuty::Abandon => {
                                    crate::vprintln!(
                                        "[PLUGIN] Load pass abandoned: the page or session changed or closed under '{}'",
                                        p.name
                                    );
                                    report_unrecorded(unrecorded_error, &unrecorded);
                                    return PassOutcome::Abandoned;
                                }
                            },
                        }
                    } else {
                        still_remaining.push(p);
                    }
                }
            }
        }

        remaining = still_remaining;
        if !progress || remaining.is_empty() {
            break;
        }
    }

    // 4. Log + reconcile: plugins with unresolved deps. Not once the helper failed: a dependency
    // it could not prepare says nothing about the plugin waiting on it. Nor while a dependency
    // waits on a store move (the answer loads the plugin), or while every missing one stays idle.
    let waiting = super::store_move::waiting_on(&remaining, held);
    let blocked = super::store_move::blocked_behind(&remaining, &loaded_names, &idle);
    for p in &remaining {
        if waiting.contains_key(&p.url) {
            crate::vprintln!("[PLUGIN] '{}' waits on a store move's answer", p.name);
        } else if blocked.contains_key(&p.url) {
            crate::vprintln!(
                "[PLUGIN] '{}' depends on a plugin that is not running",
                p.name
            );
        } else {
            crate::vprintln!("[PLUGIN] Cannot load '{}': unresolved dependencies", p.name);
        }
    }
    let unresolved = settle_unresolved(
        remaining.into_iter().map(|p| p.url).collect(),
        &waiting,
        &blocked,
        helper_failed,
    );
    failed_urls.extend(unresolved.failed);
    stopped.extend(unresolved.stopped.into_iter().map(|url| {
        (
            url,
            "Not loaded: the load pass could not prepare every plugin".to_string(),
        )
    }));
    stopped.extend(unresolved.blocked.into_iter().map(|url| {
        (
            url,
            "Not loaded: a plugin it depends on is not running".to_string(),
        )
    }));
    super::store_move::wait_for(ticket, waiting);

    report_unrecorded(unrecorded_error, &unrecorded);

    // 5. Reconciliation: auto-disable plugins that couldn't load
    let failed = failed_urls.len();
    let reconciled = if failed_urls.is_empty() {
        Reconciled::default()
    } else {
        db.call_plugins(move |pc| turn_off_failed(pc, failed_urls))
    };
    if !reconciled.off.is_empty() {
        // Not gated: the user did not ask for this, and the flag stays off on disk.
        crate::verr!(
            "[PLUGIN] Auto-disabled after a failed load: {}",
            debug_list(&reconciled.off)
        );
    }
    stopped.extend(reconciled.kept_on.into_iter().map(|url| {
        (
            url,
            "Not loaded: it could not be started, and turning it off failed".to_string(),
        )
    }));

    crate::vprintln!(
        "[PLUGIN] Startup complete: {} loaded, {failed} failed",
        loaded_names.len(),
    );

    announce_stopped(ticket, stopped);

    // 6. Startup timeout: each dispatched plugin's ready ack, watched on its own
    for (url, load_id) in dispatched_snapshot {
        crate::state::rt_handle().spawn(super::inject::watch_ack(url, load_id, ticket));
    }
    if helper_failed {
        PassOutcome::HelperFailed(reconciled.off)
    } else {
        PassOutcome::Completed(reconciled.off)
    }
}

pub(crate) fn handle_jsrt_fire_and_forget(msg: &IpcMessage) {
    match msg.channel.as_str() {
        "jsrt.session_clear" => {
            handle_session_clear(msg.args.first().and_then(|doc| doc.as_u64()));
        }
        "jsrt.session_hard_reset" => {
            // Destructive: wipes cookies, storage, token. Debug-only guard.
            if crate::logging::log_level() >= 1 {
                handle_session_hard_reset();
            }
        }
        "jsrt.plugin_ready" => {
            let url = msg.arg(0);
            let load_id: u64 = msg.arg(1).parse().unwrap_or(0);
            let nonce: u64 = msg.arg(2).parse().unwrap_or(0);
            if !url.is_empty() {
                let accepted = with_state(|state| {
                    let manager = &mut state.plugin_manager;
                    manager
                        .mark_ready(url, load_id, nonce)
                        .then(|| manager.take_ran(url, load_id))
                })
                .flatten();
                if let Some(ran) = accepted {
                    crate::vprintln!("[PLUGIN] Ready: {} (gen={})", url, load_id);
                    crate::app_state::emit_ipc_event_with_args(
                        "jsrt.plugin_ready_confirmed",
                        &[url],
                    );
                    if let Some(ran) = ran {
                        clear_previous(url.to_string(), ran);
                    }
                } else {
                    crate::vprintln!(
                        "[PLUGIN] Stale ready ack ignored: {} (gen={})",
                        url,
                        load_id
                    );
                }
            }
        }
        "jsrt.plugin_start_failed" => {
            let url = msg.arg(0);
            let load_id: u64 = msg.arg(1).parse().unwrap_or(0);
            let nonce: u64 = msg.arg(2).parse().unwrap_or(0);
            if url.is_empty() {
                return;
            }
            let failed = with_state(|state| {
                let ticket = state.ticket();
                state
                    .plugin_manager
                    .fail_loading(url, load_id, nonce)
                    .map(|failed| (ticket, failed))
            })
            .flatten();
            match failed {
                Some((ticket, failed)) => {
                    let reason = super::start_failed::bounded_reason(msg.arg(3));
                    crate::vprintln!("[PLUGIN] Failed to start: {url} (gen={load_id}): {reason}");
                    crate::state::rt_handle().spawn(super::start_failed::run(
                        url.to_string(),
                        load_id,
                        ticket,
                        failed.ran,
                        reason,
                    ));
                }
                None => {
                    crate::vprintln!("[PLUGIN] Stale failure ack ignored: {url} (gen={load_id})")
                }
            }
        }
        _ => {
            crate::vprintln!("[JSRT] Unknown fire-and-forget channel: {}", msg.channel);
        }
    }
}

/// A version that started is proven: the one it replaced is kept no longer. Off the UI thread,
/// which this ack arrives on; a failed delete only leaves a spare copy of a version that ran.
fn clear_previous(url: String, ran: String) {
    crate::state::rt_handle().spawn_blocking(move || {
        let cleared = crate::state::db()
            .call_plugins(move |pc| crate::plugins::store::clear_previous(pc, &url, &ran));
        if let Err(e) = cleared {
            crate::vprintln!("[PLUGIN] Previous version still kept: DB error: {e}");
        }
    });
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/jsrt.rs"]
mod jsrt_tests;
