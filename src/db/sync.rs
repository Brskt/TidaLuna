//! Syncing a write that a power cut must not undo, and reporting the log an unclosed run left.

use rusqlite::Connection;
use std::path::Path;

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
pub(super) fn store_of(conn: &Connection) -> String {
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
