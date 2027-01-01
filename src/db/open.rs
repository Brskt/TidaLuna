//! Opening plugins.db at launch, and repairing it when damaged. settings.db has its own repair; what
//! the page is told covers both.

use super::report_unclosed_run;
use rusqlite::{Connection, ErrorCode};
use std::path::{Path, PathBuf};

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
    pub(super) fn sqlite(path: &Path, e: &rusqlite::Error) -> Self {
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
pub(super) fn open_plugins(path: &Path) -> Result<Connection, OpenError> {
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

#[cfg(test)]
#[path = "../../tests/unit/db/open.rs"]
mod tests;
