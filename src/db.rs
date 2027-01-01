use rusqlite::{Connection, ErrorCode};
use std::future::Future;
use std::panic::AssertUnwindSafe;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, mpsc};
use std::task::{Context, Poll};
use std::thread::{JoinHandle, ThreadId};
use tokio::sync::oneshot;

mod admission;

pub(crate) use admission::{Refusal, Ticket, UNWEIGHED};

pub(crate) type BoxedFn = Box<dyn FnOnce(&mut Connection, &mut Connection) + Send + 'static>;

/// What the actor's channel carries.
enum Msg {
    Run(BoxedFn),
    /// Nothing to run: the actor drains its overflow on every message, this one included.
    Wake,
    /// Close both connections once everything queued before it has run, then answer.
    Close(mpsc::SyncSender<()>),
}

/// Operations the actor's channel holds before a sender waits. It has room for every admitted
/// operation, one write per setting, every permitted blocking call and the quit path's senders.
/// The user's decided writes, bounded by their caller, take the room left over, then the overflow.
pub(crate) const QUEUE_CAPACITY: usize = 1024;

/// Blocking calls that may hold a place in the queue at once; one more waits for a permit, out of
/// it. The callers it holds: the pass lock's holder (1), the UI thread (1), the boot (1), the
/// launch check's lane (4), the manual update check (1) and an update's apply (1).
const CALLS_AT_ONCE: usize = 9;

/// Threads that may block on a full queue at quit without a permit: on an orderly quit, the
/// `quit-flush` thread and the main thread. A forced one (repeated signal, watchdog, a refusal to
/// start) adds a few more, which the margin absorbs; a sender over it only waits.
const QUIT_SENDERS: usize = 2;

const _: () =
    assert!(admission::TOTAL_OPS + Setting::COUNT + CALLS_AT_ONCE + QUIT_SENDERS <= QUEUE_CAPACITY);

/// A setting whose newest value is all that counts: [`DbActor::post_latest`] keeps at most one
/// write per setting waiting.
#[derive(Debug, Clone, Copy)]
pub(crate) enum Setting {
    CloseToTray,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    VolumeSync,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    Asio,
    UpdateAutoCheck,
    PluginUpdateAtBoot,
    UpdateChannel,
    LogLevel,
    Console,
    Crossfade,
    VideoCodec,
    AudioCacheEnabled,
    AudioCacheGb,
    ReceiverAlwaysOn,
    UpdateSkipVersion,
    StoreRepairAck,
    WindowState,
    #[cfg(any(target_os = "windows", test))]
    SyncedOutputs,
    /// Stays last: it sizes [`Setting::COUNT`].
    OutputLevel,
}

impl Setting {
    const COUNT: usize = Self::OutputLevel as usize + 1;
}

/// Runs that did not fit in a full queue; the actor runs them before its next message. A write
/// that must land neither waits nor is refused, and may overtake messages queued earlier, as a
/// setting's newest value can.
#[derive(Default)]
struct Overflow {
    runs: Mutex<Vec<BoxedFn>>,
    /// Set when runs are pushed; the actor clears it on every message and locks only if it was set.
    waiting: AtomicBool,
}

impl Overflow {
    fn push(&self, run: BoxedFn) {
        self.runs
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(run);
        self.waiting.store(true, Ordering::Release);
    }

    fn drain(&self) -> Vec<BoxedFn> {
        if !self.waiting.swap(false, Ordering::AcqRel) {
            return Vec::new();
        }
        std::mem::take(&mut *self.runs.lock().unwrap_or_else(|e| e.into_inner()))
    }
}

/// The permits of [`CALLS_AT_ONCE`]: a blocking call takes one before it queues and gives it back
/// once answered; a call past the budget waits here, not in the queue.
struct Gate {
    free: Mutex<usize>,
    freed: Condvar,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            free: Mutex::new(CALLS_AT_ONCE),
            freed: Condvar::new(),
        }
    }
}

impl Gate {
    /// The permit is created under the lock that decremented the count, leaving no window for an
    /// unwind in between; dropping it restores the count, on unwind too.
    fn acquire(&self) -> Permit<'_> {
        let mut free = self.free.lock().unwrap_or_else(|e| e.into_inner());
        while *free == 0 {
            free = self.freed.wait(free).unwrap_or_else(|e| e.into_inner());
        }
        *free -= 1;
        Permit(self)
    }
}

struct Permit<'a>(&'a Gate);

impl Drop for Permit<'_> {
    fn drop(&mut self) {
        *self.0.free.lock().unwrap_or_else(|e| e.into_inner()) += 1;
        self.0.freed.notify_one();
    }
}

#[derive(Default)]
struct Shared {
    overflow: Overflow,
    /// The newest write of each setting not yet run.
    latest: Mutex<[Option<BoxedFn>; Setting::COUNT]>,
    admission: admission::Admission,
    gate: Gate,
}

impl Shared {
    fn latest(&self) -> MutexGuard<'_, [Option<BoxedFn>; Setting::COUNT]> {
        self.latest.lock().unwrap_or_else(|e| e.into_inner())
    }
}

/// Why an operation was not queued: refused at admission, or the queue had no room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unadmitted {
    Refused(Refusal),
    QueueFull,
}

impl From<Refusal> for Unadmitted {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<QueueFull> for Unadmitted {
    fn from(_: QueueFull) -> Self {
        Self::QueueFull
    }
}

impl std::fmt::Display for Unadmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::QueueFull => QueueFull.fmt(f),
        }
    }
}

/// The queue had no room for an operation already admitted; the operation is dropped and its
/// ticket released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueFull;

impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the database queue is full")
    }
}

/// An admitted operation that never answered: the actor stopped, dropped it, or it panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Dropped;

impl std::fmt::Display for Dropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the database dropped the operation")
    }
}

/// The result of an admitted operation, ready once the actor has run it. Polling it again after
/// completion panics, as the underlying oneshot receiver does.
pub(crate) struct Reading<R>(oneshot::Receiver<R>);

impl<R> Future for Reading<R> {
    type Output = Result<R, Dropped>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0)
            .poll(cx)
            .map_err(|_| Dropped)
    }
}

/// What the actor does, on its turn, with an operation whose caller stopped awaiting.
#[derive(Clone, Copy)]
enum IfAbandoned {
    /// A read: nobody is left to use it.
    Skip,
    /// A write: dropping it would lose it silently.
    Run,
}

/// Wraps `f` for the actor to run, answering through the [`Reading`]. An admitted operation also
/// moves in its ticket, which goes back when `f` has run, is skipped, or is dropped unrun.
fn packaged<F, R>(ticket: Option<Ticket>, if_abandoned: IfAbandoned, f: F) -> (BoxedFn, Reading<R>)
where
    F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let run: BoxedFn = Box::new(move |plugins, settings| {
        if matches!(if_abandoned, IfAbandoned::Skip) && tx.is_closed() {
            return;
        }
        let result = f(plugins, settings);
        // Release the ticket before answering: the caller this wakes may admit the next operation
        // at once.
        drop(ticket);
        let _ = tx.send(result);
    });
    (run, Reading(rx))
}

/// What kept a database from opening, as far as the user can act on it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fault {
    /// Another connection holds the file past the busy timeout.
    Locked,
    /// The file, or the folder that has to hold its `-wal`, cannot be written or created.
    Unwritable,
    /// A damaged store the repair could not put a new one in place of.
    Unreplaceable,
    Other,
}

/// A database that did not open: which file, and why.
#[derive(Debug)]
pub(crate) struct OpenError {
    path: PathBuf,
    fault: Fault,
    detail: String,
}

impl OpenError {
    fn sqlite(path: &Path, e: &rusqlite::Error) -> Self {
        let fault = match e.sqlite_error_code() {
            Some(ErrorCode::DatabaseBusy | ErrorCode::DatabaseLocked) => Fault::Locked,
            Some(ErrorCode::ReadOnly | ErrorCode::CannotOpen | ErrorCode::PermissionDenied) => {
                Fault::Unwritable
            }
            _ => Fault::Other,
        };
        Self {
            path: path.to_owned(),
            fault,
            detail: e.to_string(),
        }
    }

    /// What the launch tells the user when it stops here.
    pub(crate) fn refusal(&self) -> String {
        let file = self.path.display();
        let detail = &self.detail;
        match self.fault {
            Fault::Locked => format!(
                "TidaLunar cannot open its database {file}: another program is holding it. \
                Close any other TidaLunar and any tool reading that folder, then start again."
            ),
            Fault::Unwritable => format!(
                "TidaLunar cannot write to its data folder ({file}: {detail}). \
                Make the folder writable, then start again."
            ),
            Fault::Unreplaceable => format!(
                "TidaLunar found {file} damaged and could not replace it ({detail}). \
                Move that file, with its -wal and -shm files, out of the folder, then start again."
            ),
            Fault::Other => format!("TidaLunar cannot open its database {file} ({detail})."),
        }
    }
}

/// What every commit of a store syncs, unless a write asks for more: `NORMAL` leaves the last
/// commits to the OS write-back, which is enough for a window position or a plugin's own key.
pub(crate) const ROUTINE_SYNC: &str = "NORMAL";

/// The connection syncs each commit to the disk while this lives, then goes back to
/// `ROUTINE_SYNC`. Held across a write whose loss would undo a refusal: a setting that grants
/// when absent, a revoked grant, a plugin the user turned off or removed. A store that skips it
/// reads the refusal as consent again after a power cut. `fullfsync` makes the sync reach the
/// platter on macOS, where `fsync` stops at the drive cache; other platforms ignore it.
pub(crate) struct Stable<'c> {
    conn: &'c Connection,
    applied: bool,
}

impl<'c> Stable<'c> {
    /// A connection inside a transaction refuses the change: the write that follows still happens,
    /// and the log says it is not synced. Begin before the transaction, not inside it.
    pub(crate) fn begin(conn: &'c Connection) -> Self {
        if let Err(e) = conn.pragma_update(None, "synchronous", "FULL") {
            crate::verr!(
                "[DB]     {}: cannot sync the next write, a power cut may undo it: {e}",
                store_of(conn)
            );
            return Self {
                conn,
                applied: false,
            };
        }
        if let Err(e) = conn.pragma_update(None, "fullfsync", "ON") {
            crate::verr!(
                "[DB]     {}: cannot reach the platter with the next write: {e}",
                store_of(conn)
            );
        }
        Self {
            conn,
            applied: true,
        }
    }
}

impl Drop for Stable<'_> {
    fn drop(&mut self) {
        if !self.applied {
            return;
        }
        for (pragma, value) in [("fullfsync", "OFF"), ("synchronous", ROUTINE_SYNC)] {
            if let Err(e) = self.conn.pragma_update(None, pragma, value) {
                crate::verr!(
                    "[DB]     {}: cannot restore {pragma}: {e}",
                    store_of(self.conn)
                );
            }
        }
    }
}

/// The file a connection writes, for a log line: the guard serves every store.
fn store_of(conn: &Connection) -> String {
    conn.path()
        .and_then(|path| Path::new(path).file_name())
        .map_or_else(|| "in-memory".into(), |n| n.to_string_lossy().into_owned())
}

/// Says when a run that did not close this database left frames in its log, which a closed one
/// deletes. Called before this session writes anything; the frames counted come from a run that
/// did not close it, or from another process that still holds it open.
pub(crate) fn report_unclosed_run(conn: &Connection) {
    let frames = logged_frames(conn);
    if frames > 0 {
        crate::verr!(
            "[DB]     {}: {frames} frames left in its log (unclosed run or other holder)",
            store_of(conn)
        );
    }
}

/// Frames in the log at open. An error counts as none: it comes back from the open that
/// follows, which handles it.
fn logged_frames(conn: &Connection) -> i64 {
    // (busy, log frames, checkpointed frames); a database not in WAL mode answers -1.
    conn.query_row("PRAGMA wal_checkpoint(NOOP)", [], |row| row.get(1))
        .unwrap_or(0)
}

/// Removes the working files a run killed mid-repair left beside the two stores. No repair
/// resumes one, and every repair clears its own first: only the disk is taken back. Called once
/// the stores are open, when no other instance can be repairing them.
pub(crate) fn clear_working_files(data_dir: &Path) {
    for store in ["plugins.db", "settings.db"] {
        let _ = crate::settings::clear_working_file(&crate::settings::working_file(
            &data_dir.join(store),
        ));
    }
}

/// A file SQLite cannot read as a database (`CORRUPT`, `NOTADB`) is copied aside
/// and replaced by an empty store: plugin code is fetched again, a reinstall starts disabled, and
/// trust decisions live in settings.db. The replacement leaves a reset notice in the new store, for the
/// page to tell. Anything else (`BUSY`, `READONLY`, `CANTOPEN`) returns with the file untouched: a
/// transient fault is no reason to discard what the user installed. A file that opens is checked
/// next: see [`check_plugins`].
fn open_plugins(path: &Path) -> Result<Connection, OpenError> {
    let opened = Connection::open(path).and_then(|mut conn| {
        report_unclosed_run(&conn);
        crate::plugins::store::init_schema(&mut conn)?;
        Ok(conn)
    });
    match opened {
        Ok(conn) => check_plugins(path, conn),
        Err(e) if crate::settings::corruption(&e) => replace_plugins(path, &e),
        Err(e) => Err(OpenError::sqlite(path, &e)),
    }
}

/// Damage the open never read can still stop every uninstall later: SQLite refuses to delete a row
/// whose overflow chain is broken. A damaged index alone is rebuilt in place. Otherwise what still
/// reads is salvaged into a new file put in place of this one, with a copy kept aside. A step that
/// fails leaves the file as it opened, never worse than not checking.
fn check_plugins(path: &Path, conn: Connection) -> Result<Connection, OpenError> {
    match crate::settings::is_clean(&conn) {
        Ok(true) => return Ok(conn),
        Ok(false) => {}
        Err(e) => {
            crate::verr!("[PLUGINS] plugins.db could not be checked, it opens unchecked: {e}");
            return Ok(conn);
        }
    }
    if reindex_plugins(&conn) {
        crate::verr!("[PLUGINS] plugins.db had a damaged index, rebuilt in place");
        return Ok(conn);
    }
    let aside = crate::settings::aside_name(path);
    let new = crate::settings::working_file(path);
    let salvaged = salvage_plugins(&conn, &new, &aside);
    drop(conn);
    match salvaged.and_then(|salvage| {
        crate::settings::promote(path, &new, &aside)?;
        Ok(salvage)
    }) {
        Ok(salvage) => report_salvage(&salvage, &aside),
        Err(why) => {
            crate::verr!("[PLUGINS] plugins.db is damaged and could not be repaired: {why}");
        }
    }
    Connection::open(path)
        .and_then(|mut conn| crate::plugins::store::init_schema(&mut conn).map(|()| conn))
        .map_err(|e| OpenError::sqlite(path, &e))
}

/// Whether a `REINDEX` left the store clean; a `REINDEX` that did not is rolled back.
fn reindex_plugins(conn: &Connection) -> bool {
    let rebuilt = conn.unchecked_transaction().and_then(|tx| {
        if tx.execute_batch("REINDEX").is_err() || !crate::settings::is_clean(&tx).unwrap_or(false)
        {
            return Ok(false);
        }
        tx.commit().map(|()| true)
    });
    rebuilt.unwrap_or(false)
}

/// Writes what still reads of `damaged` to `new`, the reset notice naming `aside` inside it. `new`
/// is closed on return, and removed when the write failed.
fn salvage_plugins(
    damaged: &Connection,
    new: &Path,
    aside: &Path,
) -> Result<crate::plugins::store::Salvage, String> {
    crate::settings::clear_working_file(new)?;
    let written = Connection::open(new).and_then(|mut out| {
        let salvage = crate::plugins::store::salvage_into(damaged, &mut out)?;
        crate::plugins::store::record_salvage(
            &out,
            &aside.to_string_lossy(),
            &salvage.discarded,
            salvage.is_partial(),
        )?;
        out.close().map_err(|(_, e)| e)?;
        Ok(salvage)
    });
    written.map_err(|e| {
        let _ = crate::settings::clear_working_file(new);
        format!("salvage into {}: {e}", new.display())
    })
}

fn report_salvage(salvage: &crate::plugins::store::Salvage, aside: &Path) {
    // Debug-quoted: each url and key comes from a plugin.
    let left_out: Vec<String> = salvage
        .discarded
        .iter()
        .map(|d| format!("{:?} ({})", d.url, d.reason))
        .chain(
            salvage
                .lost_storage
                .iter()
                .map(|(namespace, key)| format!("the value {key:?} of {namespace:?}")),
        )
        .collect();
    crate::verr!(
        "[PLUGINS] plugins.db was damaged, a copy is kept as {}; {} plugins kept, left out: {}{}",
        aside.display(),
        salvage.kept,
        if left_out.is_empty() {
            "nothing".to_string()
        } else {
            left_out.join(", ")
        },
        if salvage.complete {
            ""
        } else {
            "; some rows could not be reached and are gone unnamed"
        }
    );
}

/// The copies an earlier reset named and the page never told of, read from the file about to be
/// replaced. A file from before the notice existed holds none; one that cannot be read tells
/// nothing, and those copies stay beside it, unnamed.
fn earlier_resets(path: &Path) -> Vec<String> {
    let read = Connection::open(path).and_then(|conn| {
        let table: i64 = conn.query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'reset_notice'",
            [],
            |row| row.get(0),
        )?;
        if table == 0 {
            return Ok(Vec::new());
        }
        crate::plugins::store::recorded_resets(&conn)
    });
    read.unwrap_or_else(|e| {
        crate::verr!(
            "[PLUGINS] earlier reset notices of the damaged plugins.db cannot be read, their copies stay unnamed: {e}"
        );
        Vec::new()
    })
}

/// The empty store that takes the place of the damaged `path`, with the reset notice already in it:
/// the copies earlier resets named, then `aside`. Nothing is on disk yet.
fn replacement_store(path: &Path, aside: &Path) -> rusqlite::Result<Connection> {
    let mut fresh = Connection::open_in_memory()?;
    crate::plugins::store::init_schema(&mut fresh)?;
    for named in earlier_resets(path)
        .into_iter()
        .chain([aside.to_string_lossy().into_owned()])
    {
        crate::plugins::store::record_reset(&fresh, &named)?;
    }
    Ok(fresh)
}

/// The store is built in memory with the reset notice inside it, then put in place of the damaged
/// file: the notice and the replacement are one rename (a crash leaves both or neither). The
/// failed open has already folded a `-wal` no other connection holds into the file; a `-wal`
/// that remains is a live holder's and `replace_naming` refuses.
fn replace_plugins(path: &Path, cause: &rusqlite::Error) -> Result<Connection, OpenError> {
    let unreplaceable = |why: String| OpenError {
        path: path.to_owned(),
        fault: Fault::Unreplaceable,
        detail: format!("{cause}; {why}"),
    };
    let aside = crate::settings::aside_name(path);
    let fresh = replacement_store(path, &aside).map_err(|e| unreplaceable(e.to_string()))?;
    crate::settings::replace_naming(path, &fresh, &aside).map_err(unreplaceable)?;
    crate::verr!(
        "[PLUGINS] plugins.db was damaged ({cause}), a copy is kept as {}; plugins start empty",
        aside.display()
    );
    Connection::open(path)
        .and_then(|mut conn| crate::plugins::store::init_schema(&mut conn).map(|()| conn))
        .map_err(|e| OpenError::sqlite(path, &e))
}

/// What the page owes the user of the repairs the stores made at launch. The settings notice keeps
/// its own shape, and `plugins` appears only when plugins.db was replaced: one banner tells both.
#[derive(Debug, serde::Serialize)]
pub(crate) struct PendingRepairs {
    #[serde(flatten)]
    settings: Option<crate::settings::RepairNotice>,
    #[serde(skip_serializing_if = "Option::is_none")]
    plugins: Option<crate::plugins::store::PluginsReset>,
}

/// The repairs the user has not been told of; `None` when there are none. A plugins notice that
/// cannot be read stays in its store for the next ask.
pub(crate) fn pending_repairs(
    plugins: &Connection,
    settings: &Connection,
) -> Option<PendingRepairs> {
    let settings = crate::settings::pending_notice(settings);
    let plugins = crate::plugins::store::pending_reset(plugins).unwrap_or_else(|e| {
        crate::verr!(
            "[PLUGINS] cannot read the pending reset notice, it stays for the next ask: {e}"
        );
        None
    });
    (settings.is_some() || plugins.is_some()).then_some(PendingRepairs { settings, plugins })
}

/// The banner of `pending_repairs` is on the page's screen: both stores drop what it told.
pub(crate) fn acknowledge_repairs(plugins: &Connection, settings: &Connection) {
    crate::settings::acknowledge_repair_notice(settings);
    if let Err(e) = crate::plugins::store::acknowledge_resets(plugins) {
        crate::verr!("[PLUGINS] cannot clear the reset notice, it will be shown again: {e}");
    }
}

/// Handle to the database actor thread.
///
/// All SQLite operations go through [`call`](DbActor::call), which sends a
/// closure to the dedicated thread and blocks until the result is ready.
///
/// `DbActor` is `Clone + Send + Sync`: a channel sender, and the actor thread every clone shares.
#[derive(Clone)]
pub(crate) struct DbActor {
    tx: mpsc::SyncSender<Msg>,
    shared: Arc<Shared>,
    // Declared after `tx`, which drops first: the join would otherwise wait on a loop this
    // sender keeps open.
    actor: Arc<ActorThread>,
}

/// The actor thread, joined when the last handle drops. Dropping the last one then means both
/// connections are closed: the last close of a WAL database holds an exclusive lock while it
/// checkpoints, and a reopen of the same files during that cleanup fails with `SQLITE_BUSY`
/// (https://www.sqlite.org/wal.html, "Sometimes Queries Return SQLITE_BUSY In WAL Mode").
struct ActorThread {
    /// For re-entrancy detection: a call from this thread would wait on its own reply.
    id: ThreadId,
    handle: Option<JoinHandle<()>>,
}

impl Drop for ActorThread {
    fn drop(&mut self) {
        // A closure on the actor thread may hold the last clone; joining there waits on itself.
        if std::thread::current().id() == self.id {
            return;
        }
        if let Some(handle) = self.handle.take() {
            // The loop catches its operations' panics: the thread ends once every sender is gone.
            let _ = handle.join();
        }
    }
}

impl DbActor {
    /// Spawn the database actor thread and open both databases.
    ///
    /// The actor thread owns `plugins.db` and `settings.db` connections.
    /// Returns once both connections are open and schema is initialized.
    pub fn open(data_dir: &Path) -> Result<Self, OpenError> {
        let (tx, rx) = mpsc::sync_channel::<Msg>(QUEUE_CAPACITY);
        let (init_tx, init_rx) = mpsc::sync_channel::<Result<(), OpenError>>(0);
        let data_dir = data_dir.to_owned();
        let shared = Arc::new(Shared::default());
        let actor_shared = Arc::clone(&shared);

        let handle = std::thread::Builder::new()
            .name("db-actor".into())
            .spawn(move || {
                let result = (|| -> Result<(Connection, Connection), OpenError> {
                    let plugins_conn = open_plugins(&data_dir.join("plugins.db"))?;
                    let settings_path = data_dir.join("settings.db");
                    // Checked and, when damaged, rebuilt: what it did waits in the store for the
                    // page.
                    let (settings_conn, _) = crate::settings::open(&settings_path)
                        .map_err(|e| OpenError::sqlite(&settings_path, &e))?;
                    Ok((plugins_conn, settings_conn))
                })();

                let (mut plugins_conn, mut settings_conn) = match result {
                    Ok(conns) => {
                        let _ = init_tx.send(Ok(()));
                        conns
                    }
                    Err(e) => {
                        let _ = init_tx.send(Err(e));
                        return;
                    }
                };

                // A panicking operation is abandoned, not the thread: dead, it would drop every
                // later write and hang every caller. The unwind rolls back its transaction and
                // drops its `Stable`, which leaves the connections usable; its other work is lost.
                let mut run = |f: BoxedFn| {
                    let call = AssertUnwindSafe(|| f(&mut plugins_conn, &mut settings_conn));
                    if let Err(payload) = std::panic::catch_unwind(call) {
                        crate::verr!(
                            "[DB]     A queued operation panicked and was abandoned: {}",
                            crate::platform::refusal::panic_message(&*payload)
                        );
                    }
                };
                let mut asked_to_close = None;
                // The overflow drains ahead of each message: a `flush` or a `Close` answers only
                // once every run deferred before it was sent has run.
                while let Ok(msg) = rx.recv() {
                    actor_shared.overflow.drain().into_iter().for_each(&mut run);
                    match msg {
                        Msg::Run(f) => run(f),
                        Msg::Wake => {}
                        Msg::Close(done) => {
                            asked_to_close = Some(done);
                            break;
                        }
                    }
                }
                actor_shared.overflow.drain().into_iter().for_each(&mut run);
                drop(run);
                close_connection(plugins_conn);
                close_connection(settings_conn);
                if let Some(done) = asked_to_close {
                    let _ = done.send(());
                }
            })
            .expect("failed to spawn db-actor thread");

        // A failed open joins too: its half-open connections close before the error returns.
        let actor = Arc::new(ActorThread {
            id: handle.thread().id(),
            handle: Some(handle),
        });
        init_rx.recv().expect("db-actor init channel closed")?;
        Ok(Self { tx, shared, actor })
    }

    /// Execute a closure on the database actor thread with both connections.
    ///
    /// Prefer [`call_plugins`] or [`call_settings`] for single-DB operations. Waits for one of
    /// [`CALLS_AT_ONCE`] permits first. A caller a plugin can multiply uses an admitted operation
    /// instead.
    ///
    /// # Panics
    ///
    /// Panics if called from the db-actor thread itself (re-entrancy would
    /// deadlock: the thread blocks waiting for its own response).
    pub fn call<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        assert!(
            std::thread::current().id() != self.actor.id,
            "DbActor::call() invoked from the db-actor thread - this would deadlock"
        );
        // Taken after the check: from the actor thread, waiting for a permit would hang on holders
        // that wait for the actor, instead of panicking.
        let _permit = self.shared.gate.acquire();
        let (resp_tx, resp_rx) = mpsc::sync_channel::<R>(0);
        self.tx
            .send(Msg::Run(Box::new(move |pc, sc| {
                let _ = resp_tx.send(f(pc, sc));
            })))
            .expect("the db-actor has stopped");
        resp_rx
            .recv()
            .expect("the db-actor dropped the operation: it panicked, or the actor stopped first")
    }

    /// Queue a closure on the actor thread without waiting for its result, blocking while the queue
    /// is full (dropping a write would lose it silently). For callers that may wait, like the quit
    /// path. Runs in submission order, but the overflow's runs go ahead of queued messages.
    ///
    /// The UI thread uses [`post_latest`](DbActor::post_latest) or [`try_post`](DbActor::try_post).
    pub fn post<F>(&self, f: F)
    where
        F: FnOnce(&mut Connection, &mut Connection) + Send + 'static,
    {
        if self.tx.send(Msg::Run(Box::new(f))).is_err() {
            // Nothing awaits a post; this log is the only place the loss can surface.
            crate::verr!("[DB]     Queued operation dropped: the db-actor has stopped");
        }
    }

    /// Queue `f` unless the queue is full: then it is dropped unrun and false is returned. Never
    /// waits. A stopped actor drops `f` too, with true returned: `f` must answer its caller when
    /// dropped as well as when run, like the reply of `answer_from_db`.
    pub fn try_post<F>(&self, f: F) -> bool
    where
        F: FnOnce(&mut Connection, &mut Connection) + Send + 'static,
    {
        self.try_send_run(Box::new(f)).is_ok()
    }

    /// Returns the run when the queue is full. A stopped actor drops it and logs the loss, as
    /// `post` does.
    fn try_send_run(&self, f: BoxedFn) -> Result<(), BoxedFn> {
        match self.tx.try_send(Msg::Run(f)) {
            Ok(()) => Ok(()),
            Err(mpsc::TrySendError::Full(msg)) => {
                let Msg::Run(f) = msg else {
                    unreachable!("only a run was sent")
                };
                Err(f)
            }
            Err(mpsc::TrySendError::Disconnected(_)) => {
                crate::verr!("[DB]     Queued operation dropped: the db-actor has stopped");
                Ok(())
            }
        }
    }

    /// Queue `f`, or hand it to the actor's overflow when the queue is full. Never waits and never
    /// refuses. It serves a write that must land: one from a caller that cannot wait (the UI
    /// thread, an `AppState` lock holder), or one the user decided.
    fn defer(&self, f: BoxedFn) {
        if let Err(f) = self.try_send_run(f) {
            self.shared.overflow.push(f);
            // A full queue needs no wake: it holds a message the actor has yet to take, and the
            // actor drains the overflow before running that message.
            let _ = self.tx.try_send(Msg::Wake);
        }
    }

    /// Keeps at most one write of `key` waiting: it holds the queue position of the first closure
    /// but runs the newest one; a read queued in between may see a value submitted after the read.
    /// Never waits.
    pub fn post_latest<F>(&self, key: Setting, f: F)
    where
        F: FnOnce(&mut Connection, &mut Connection) + Send + 'static,
    {
        let mut latest = self.shared.latest();
        // Queued under the lock, before any other caller can see the slot occupied: a caller that
        // merely replaces the value, then flushes, finds the write already queued.
        if latest[key as usize].replace(Box::new(f)).is_none() {
            let shared = Arc::clone(&self.shared);
            self.defer(Box::new(move |plugins, settings| {
                let newest = shared.latest()[key as usize].take();
                if let Some(write) = newest {
                    write(plugins, settings);
                }
            }));
        }
    }

    /// Reserves a place for one operation of `bytes` from `source` (a plugin's id, `""` for the
    /// page), or returns the refusal. The place lasts until the ticket drops: move it into the
    /// operation.
    pub fn admit(&self, source: &str, bytes: usize) -> Result<Ticket, Refusal> {
        self.shared.admission.admit(source, bytes)
    }

    /// Admit a read of `bytes` from `source` and queue it, never waiting: its result comes through
    /// the [`Reading`]. A read nobody awaits any more is skipped when its turn comes.
    pub fn read_admitted<F, R>(
        &self,
        source: &str,
        bytes: usize,
        f: F,
    ) -> Result<Reading<R>, Unadmitted>
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let ticket = self.admit(source, bytes)?;
        Ok(self.read_with(ticket, f)?)
    }

    /// [`read_admitted`](DbActor::read_admitted) with a ticket taken earlier, for a caller that
    /// admits before doing work that a refusal would waste.
    pub fn read_with<F, R>(&self, ticket: Ticket, f: F) -> Result<Reading<R>, QueueFull>
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.queue_admitted(ticket, IfAbandoned::Skip, f)
    }

    /// [`read_admitted`](DbActor::read_admitted) for a write, which runs even once nobody awaits
    /// it.
    pub fn write_admitted<F, R>(
        &self,
        source: &str,
        bytes: usize,
        f: F,
    ) -> Result<Reading<R>, Unadmitted>
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let ticket = self.admit(source, bytes)?;
        Ok(self.queue_admitted(ticket, IfAbandoned::Run, f)?)
    }

    /// Queue a write the user decided, whose result comes through the [`Reading`]. Never waits
    /// and never refuses, whatever plugins have queued: the caller bounds how many it sends, as
    /// the attempt bound of `registerNative` does for its trust writes. Runs even unawaited.
    pub fn write_decided<F, R>(&self, f: F) -> Reading<R>
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (run, reading) = packaged(None, IfAbandoned::Run, f);
        self.defer(run);
        reading
    }

    fn queue_admitted<F, R>(
        &self,
        ticket: Ticket,
        if_abandoned: IfAbandoned,
        f: F,
    ) -> Result<Reading<R>, QueueFull>
    where
        F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        let (run, reading) = packaged(Some(ticket), if_abandoned, f);
        self.try_send_run(run)
            .map(|()| reading)
            .map_err(|_| QueueFull)
    }

    /// Block until every operation queued before this call has finished.
    ///
    /// The actor drains in order: a zero-capacity rendezvous queued behind them answers
    /// only once they are done. Quit paths need it: [`post`](DbActor::post) lets the caller
    /// move on before the write reaches disk, and process exit drops whatever is still queued.
    ///
    /// # Panics
    ///
    /// Panics if called from the db-actor thread itself, which would wait on its own reply.
    pub fn flush(&self) {
        self.rendezvous("flush", |done| {
            Msg::Run(Box::new(move |_, _| {
                let _ = done.send(());
            }))
        });
    }

    /// Run what is queued, then close both connections; the last close of a WAL database deletes
    /// its `-wal` and `-shm`. A second call, like any later operation, finds the actor gone.
    ///
    /// # Panics
    ///
    /// Panics if called from the db-actor thread itself, which would wait on its own reply.
    pub fn close(&self) {
        self.rendezvous("close", Msg::Close);
    }

    /// Queue what `msg` makes of a zero-capacity answer channel and wait for the answer, which
    /// comes once everything queued before it has run. Returns at once when the actor is gone.
    fn rendezvous(&self, what: &str, msg: impl FnOnce(mpsc::SyncSender<()>) -> Msg) {
        assert!(
            std::thread::current().id() != self.actor.id,
            "DbActor::{what}() invoked from the db-actor thread - this would deadlock"
        );
        let (done_tx, done_rx) = mpsc::sync_channel::<()>(0);
        if self.tx.send(msg(done_tx)).is_ok() {
            let _ = done_rx.recv();
        }
    }

    /// Execute a closure with the `plugins.db` connection.
    pub fn call_plugins<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.call(move |pc, _| f(pc))
    }

    /// Execute a closure with the `settings.db` connection.
    pub fn call_settings<F, R>(&self, f: F) -> R
    where
        F: FnOnce(&mut Connection) -> R + Send + 'static,
        R: Send + 'static,
    {
        self.call(move |_, sc| f(sc))
    }
}

/// A drop would discard the error, and a close refused by an unfinished statement neither
/// checkpoints nor deletes the log.
fn close_connection(conn: Connection) {
    let name = store_of(&conn);
    if let Err((_, e)) = conn.close() {
        crate::verr!("[DB]     {name} not closed, its log stays for the next launch: {e}");
    }
}

#[cfg(test)]
#[path = "../tests/unit/db.rs"]
mod tests;
