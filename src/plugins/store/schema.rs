//! The tables of plugins.db, and the migrations of a store an older build wrote.

use super::version::content_hash;
use crate::db::ROUTINE_SYNC;
use rusqlite::{Connection, params};

pub(crate) fn init_schema(conn: &mut Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "journal_mode", "WAL")?;
    // A write whose loss would undo a refusal takes `Stable` itself, as `disable` and `uninstall` do.
    conn.pragma_update(None, "synchronous", ROUTINE_SYNC)?;
    enforce_foreign_keys(conn)?;

    // The code lives apart: SQLite walks a row's large value to reach any column stored after it.
    // `plugin_previous` keeps the version an update replaced until the new one starts once;
    // `plugin_refused` names a version that failed to start, which no launch pulls again.
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS plugins (
            url       TEXT PRIMARY KEY,
            name      TEXT NOT NULL,
            manifest  TEXT NOT NULL,
            hash      TEXT,
            enabled   INTEGER DEFAULT 0,
            installed INTEGER DEFAULT 0
        );
        CREATE TABLE IF NOT EXISTS plugin_code (
            url          TEXT PRIMARY KEY REFERENCES plugins(url) ON DELETE CASCADE ON UPDATE CASCADE,
            content_hash TEXT NOT NULL,
            code         TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS plugin_storage (
            namespace TEXT NOT NULL,
            key       TEXT NOT NULL,
            value     TEXT NOT NULL,
            PRIMARY KEY (namespace, key)
        );
        CREATE TABLE IF NOT EXISTS reset_notice (
            aside TEXT PRIMARY KEY
        );
        CREATE TABLE IF NOT EXISTS reset_discarded (
            url  TEXT PRIMARY KEY,
            name TEXT,
            why  TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS plugin_previous (
            url          TEXT PRIMARY KEY REFERENCES plugins(url) ON DELETE CASCADE ON UPDATE CASCADE,
            hash         TEXT,
            content_hash TEXT NOT NULL,
            manifest     TEXT NOT NULL,
            code         TEXT NOT NULL
        );
        CREATE TABLE IF NOT EXISTS plugin_refused (
            url   TEXT PRIMARY KEY REFERENCES plugins(url) ON DELETE CASCADE ON UPDATE CASCADE,
            token TEXT NOT NULL
        );",
    )?;

    // Migration: whether a reset kept what still read, for the page to tell it from an empty store,
    // and whether it may have lost something it could not name.
    for column in ["salvaged", "incomplete"] {
        match conn.execute(
            &format!("ALTER TABLE reset_notice ADD COLUMN {column} INTEGER NOT NULL DEFAULT 0"),
            [],
        ) {
            Ok(_) => {}
            Err(e) if e.to_string().contains("duplicate column name") => {}
            Err(e) => return Err(e),
        }
    }

    // Migration: ever_dispatched column for zombie cleanup guard
    match conn.execute(
        "ALTER TABLE plugins ADD COLUMN ever_dispatched INTEGER DEFAULT 0",
        [],
    ) {
        Ok(_) => {
            // New column - backfill ALL installed plugins (fail-closed:
            // any existing plugin may have been dispatched in a past session)
            conn.execute(
                "UPDATE plugins SET ever_dispatched = 1 WHERE installed = 1",
                [],
            )?;
        }
        Err(e) if e.to_string().contains("duplicate column name") => {
            // Already migrated
        }
        Err(e) => return Err(e),
    }

    move_code_out_of_plugins(conn)
}

/// `plugin_code` follows its `plugins` row through the cascade. A SQLite linked from the system
/// may default to keys off, and the pragma does nothing inside a transaction: read back, not assumed.
fn enforce_foreign_keys(conn: &Connection) -> rusqlite::Result<()> {
    conn.pragma_update(None, "foreign_keys", true)?;
    if conn.pragma_query_value(None, "foreign_keys", |row| row.get(0))? {
        return Ok(());
    }
    Err(rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some("foreign keys cannot be enabled on plugins.db".into()),
    ))
}

/// Copies each code of a store from before `plugin_code` into it, then drops the column, all in
/// one transaction. A row is read one at a time: a code can weigh up to the fetch cap.
fn move_code_out_of_plugins(conn: &mut Connection) -> rusqlite::Result<()> {
    let has_code: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('plugins') WHERE name = 'code')",
        [],
        |row| row.get(0),
    )?;
    if !has_code {
        return Ok(());
    }
    let tx = conn.transaction()?;
    {
        let mut read = tx.prepare("SELECT url, code FROM plugins WHERE code IS NOT NULL")?;
        let mut write =
            tx.prepare("INSERT INTO plugin_code (url, content_hash, code) VALUES (?1, ?2, ?3)")?;
        let mut rows = read.query([])?;
        while let Some(row) = rows.next()? {
            let (url, code): (String, String) = (row.get(0)?, row.get(1)?);
            write.execute(params![url, content_hash(&code), code])?;
        }
    }
    tx.execute("ALTER TABLE plugins DROP COLUMN code", [])?;
    tx.commit()
}

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/schema.rs"]
mod tests;
