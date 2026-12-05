//! The checkpoint of the cache index's write-ahead log, run by a thread of its own on a second
//! connection, keeping its cost out of every commit made under the cache lock.

use rusqlite::Connection;
use rusqlite::hooks::Wal;
use std::ffi::c_int;
use std::path::Path;
use std::sync::{Arc, Condvar, Mutex};
use std::thread::JoinHandle;

/// Pages of log a checkpoint is owed at: SQLite's own default for its automatic one.
const WAL_PAGES: c_int = 1000;

/// What a reset log file is cut to: a little above the log a checkpoint leaves behind.
const WAL_FILE_LIMIT: i64 = 8 * 1024 * 1024;

#[derive(Default)]
struct Mailbox {
    wake: bool,
    stop: bool,
}

#[derive(Default)]
struct Shared {
    mailbox: Mutex<Mailbox>,
    bell: Condvar,
}

impl Shared {
    fn mailbox(&self) -> std::sync::MutexGuard<'_, Mailbox> {
        self.mailbox.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn ring(&self) {
        self.mailbox().wake = true;
        self.bell.notify_one();
    }
}

/// SQLite's own checkpoint back on `conn`, for a start that turned it off and then failed: without
/// it nothing would checkpoint the log until the index closes.
fn restore_auto_checkpoint(conn: &Connection) {
    if let Err(e) = conn.pragma_update(None, "wal_autocheckpoint", WAL_PAGES) {
        crate::verr!("[CACHE]  Automatic checkpoint left off, the log grows until close: {e}");
    }
}

/// Stop the thread and wait for it; a checkpoint under way finishes first.
fn halt(shared: &Shared, thread: JoinHandle<()>) {
    shared.mailbox().stop = true;
    shared.bell.notify_one();
    let _ = thread.join();
}

/// Only ever built hooked: `stop` ends the thread, and the hook goes with the connection.
pub(super) struct Checkpointer {
    shared: Arc<Shared>,
    thread: JoinHandle<()>,
}

impl Checkpointer {
    /// Take the checkpoint off `conn`: a thread with a connection of its own to `db_path`, woken
    /// by `conn`'s commit hook once the log is [`WAL_PAGES`] long. `None` when it cannot start,
    /// and then `conn` keeps SQLite's automatic checkpoint, which only this success turns off.
    pub(super) fn start(conn: &mut Connection, db_path: &Path) -> Option<Self> {
        let side = Connection::open(db_path)
            .inspect_err(|e| crate::vprintln!("[CACHE]  No checkpoint connection: {e}"))
            .ok()?;
        let shared = Arc::new(Shared::default());
        let thread = std::thread::Builder::new()
            .name("cache-checkpoint".into())
            .spawn({
                let shared = Arc::clone(&shared);
                move || run(&side, &shared)
            })
            .inspect_err(|e| crate::vprintln!("[CACHE]  No checkpoint thread: {e}"))
            .ok()?;
        let armed = conn
            .pragma_update(None, "wal_autocheckpoint", 0)
            .and_then(|()| conn.pragma_update(None, "journal_size_limit", WAL_FILE_LIMIT));
        if let Err(e) = armed {
            crate::vprintln!("[CACHE]  Checkpoint pragmas refused: {e}");
            halt(&shared, thread);
            restore_auto_checkpoint(conn);
            return None;
        }
        // After the pragma, which would replace it. Runs on the writer's thread and only rings the
        // bell; it owns a count of `shared`, freed by SQLite with the connection: no commit can
        // reach a `Shared` that is gone. Always OK: an error would fail a committed statement.
        let hooked = conn.wal_hook(Some({
            let shared = Arc::clone(&shared);
            move |_: &mut Wal, pages: c_int| {
                if pages >= WAL_PAGES {
                    shared.ring();
                }
                Ok(())
            }
        }));
        if let Err(e) = hooked {
            crate::vprintln!("[CACHE]  Checkpoint hook refused: {e}");
            halt(&shared, thread);
            restore_auto_checkpoint(conn);
            return None;
        }
        // The log a previous session left, checkpointed without waiting for the first writes.
        shared.ring();
        Some(Self { shared, thread })
    }

    /// End the thread (the caller takes the connection down after this returns): a checkpoint
    /// cannot be running on a connection that is being closed. The hook stays until then, ringing
    /// a bell nobody answers.
    pub(super) fn stop(self) {
        halt(&self.shared, self.thread);
    }
}

fn run(side: &Connection, shared: &Shared) {
    loop {
        {
            let mut mailbox = shared.mailbox();
            while !mailbox.wake && !mailbox.stop {
                mailbox = shared.bell.wait(mailbox).unwrap_or_else(|e| e.into_inner());
            }
            if mailbox.stop {
                return;
            }
            mailbox.wake = false;
        }
        // Copies what it can without waiting for a reader or a writer, and never takes the
        // writer lock: a commit is never held up by it. A log it could not finish is picked up
        // again by the next commit past the threshold.
        if let Err(e) = side.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |_| Ok(())) {
            crate::verr!("[CACHE]  Checkpoint failed: {e}");
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/cache/checkpoint.rs"]
mod tests;
