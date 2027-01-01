use super::name::PluginName;
use crate::db::{ROUTINE_SYNC, Stable};
use rusqlite::{Connection, params};

mod dependencies;
mod names;
mod salvage;
mod storage;
mod version;

pub(crate) use dependencies::{
    LunaMeta, Unmet, check_dependencies_satisfied, dependency_names, find_dependants,
    find_enabled_dependants, parse_luna_meta,
};
pub(crate) use names::{case_twin_installed, dedup_same_name};
pub(crate) use salvage::{Discarded, Salvage, salvage_into};
pub(crate) use storage::{storage_del, storage_get, storage_keys, storage_set};
pub(crate) use version::{
    FailedVersion, RollbackOutcome, StoredPlugin, StoredVersion, UpdateOutcome, clear_previous,
    content_hash, install, rollback, stored, stored_urls, stored_version, update, version_token,
};

#[derive(Debug, serde::Serialize)]
pub(crate) struct PluginInfo {
    pub url: String,
    pub name: String,
    pub manifest: String,
    pub hash: Option<String>,
    pub enabled: bool,
    pub installed: bool,
    /// Why this plugin cannot load, shown on its card. Carried by the row rather than sent as an
    /// event: the startup pass that disables such a plugin runs before the page listens.
    #[serde(rename = "loadError", skip_serializing_if = "Option::is_none")]
    pub load_error: Option<String>,
}

/// Why a stored plugin cannot load, read off its own row: the same refusal an enable meets, and
/// still there after the restart that disabled it.
pub(crate) fn load_refusal(name: &str, manifest: &str) -> Option<String> {
    match PluginName::parse(name) {
        Err(refused) => Some(refused.to_string()),
        Ok(_) => parse_luna_meta(manifest).err(),
    }
}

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

/// What the user is told of the repairs of plugins.db: where the copies of the damaged files are
/// kept, and the plugins a repair could not carry over.
#[derive(Debug, Clone, Default, PartialEq, serde::Serialize)]
pub(crate) struct PluginsReset {
    pub(crate) asides: Vec<String>,
    /// Every repair kept what still read. False once one replaced the store by an empty one.
    pub(crate) salvaged: bool,
    /// A repair may have lost something it could not name.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub(crate) incomplete: bool,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub(crate) discarded: Vec<DiscardedPlugin>,
}

/// A plugin a repair left out, as the page names it: the user installs it again from `url`.
#[derive(Debug, Clone, PartialEq, serde::Serialize)]
pub(crate) struct DiscardedPlugin {
    pub(crate) url: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) name: Option<String>,
    pub(crate) why: String,
}

/// A repair that kept what still read: its copy, and each plugin it left out. Written into the
/// store that replaces the damaged one, as [`record_reset`] is.
pub(crate) fn record_salvage(
    conn: &Connection,
    aside: &str,
    discarded: &[Discarded],
    incomplete: bool,
) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO reset_notice (aside, salvaged, incomplete) VALUES (?1, 1, ?2)",
        params![aside, incomplete],
    )?;
    for plugin in discarded {
        record_discarded(
            conn,
            &DiscardedPlugin {
                url: plugin.url.clone(),
                name: plugin.name.clone(),
                why: plugin.reason.why().to_string(),
            },
        )?;
    }
    Ok(())
}

fn record_discarded(conn: &Connection, plugin: &DiscardedPlugin) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR REPLACE INTO reset_discarded (url, name, why) VALUES (?1, ?2, ?3)",
        params![plugin.url, plugin.name, plugin.why],
    )
    .map(drop)
}

fn recorded_discarded(conn: &Connection) -> rusqlite::Result<Vec<DiscardedPlugin>> {
    conn.prepare("SELECT url, name, why FROM reset_discarded ORDER BY rowid")?
        .query_map([], |row| {
            Ok(DiscardedPlugin {
                url: row.get(0)?,
                name: row.get(1)?,
                why: row.get(2)?,
            })
        })?
        .collect()
}

/// One copy of a damaged store the user has not been told of. Written into the store that
/// replaces it: the row exists exactly when the replacement does.
pub(crate) fn record_reset(conn: &Connection, aside: &str) -> rusqlite::Result<()> {
    conn.execute(
        "INSERT OR IGNORE INTO reset_notice (aside) VALUES (?1)",
        params![aside],
    )
    .map(drop)
}

/// The copies named by the resets not yet told, oldest row first.
pub(crate) fn recorded_resets(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    conn.prepare("SELECT aside FROM reset_notice ORDER BY rowid")?
        .query_map([], |row| row.get::<_, String>(0))?
        .collect()
}

/// The resets the user has not been told of, from this launch or an earlier one. A copy that is no
/// longer on disk is left out: naming it would send the user to a file that is gone.
pub(crate) fn pending_reset(conn: &Connection) -> rusqlite::Result<Option<PluginsReset>> {
    let recorded = recorded_resets(conn)?;
    if recorded.is_empty() {
        return Ok(None);
    }
    let asides = recorded
        .into_iter()
        .filter(|aside| std::path::Path::new(aside).exists())
        .collect();
    let emptied: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM reset_notice WHERE salvaged = 0)",
        [],
        |row| row.get(0),
    )?;
    let incomplete: bool = conn.query_row(
        "SELECT EXISTS (SELECT 1 FROM reset_notice WHERE incomplete = 1)",
        [],
        |row| row.get(0),
    )?;
    Ok(Some(PluginsReset {
        asides,
        salvaged: !emptied,
        incomplete,
        discarded: recorded_discarded(conn)?,
    }))
}

/// The banner is on the page's screen: the resets are told, and the notice with its list of
/// plugins left out is deleted in one transaction.
pub(crate) fn acknowledge_resets(conn: &Connection) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM reset_notice", [])?;
    tx.execute("DELETE FROM reset_discarded", [])?;
    tx.commit()
}

/// Mark a plugin as having had its code dispatched at least once.
/// Called AFTER eval_js returns true. Separate from enable() (which is DB-first, before dispatch).
pub(crate) fn mark_ever_dispatched(conn: &mut Connection, url: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE plugins SET ever_dispatched = 1 WHERE url = ?1",
        params![url],
    )?;
    Ok(())
}

/// The installed plugins. A failed read is an error, never a shorter list: the page drops every
/// plugin a list leaves out.
pub(crate) fn list(conn: &mut Connection) -> rusqlite::Result<Vec<PluginInfo>> {
    let mut stmt = conn.prepare(
        "SELECT url, name, manifest, hash, enabled, installed FROM plugins WHERE installed = 1",
    )?;
    stmt.query_map([], |row| {
        let name: String = row.get(1)?;
        let manifest: String = row.get(2)?;
        Ok(PluginInfo {
            url: row.get(0)?,
            load_error: load_refusal(&name, &manifest),
            name,
            manifest,
            hash: row.get(3)?,
            enabled: row.get::<_, i32>(4)? != 0,
            installed: row.get::<_, i32>(5)? != 0,
        })
    })?
    .collect()
}

/// Removes the plugin and its storage, on the disk before this returns: a removal a power cut took
/// back would bring the plugin back, code and enabled flag included. One transaction: the two
/// deletes are one commit and one sync.
pub(crate) fn uninstall(conn: &mut Connection, url: &str) -> rusqlite::Result<()> {
    let _stable = Stable::begin(conn);
    remove_rows(conn, url)
}

/// `uninstall` for every plugin, under the same sync.
pub(crate) fn uninstall_all(conn: &mut Connection) -> rusqlite::Result<()> {
    let _stable = Stable::begin(conn);
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM plugins", [])?;
    tx.execute("DELETE FROM plugin_storage", [])?;
    tx.commit()
}

/// The plugin's rows in one transaction, on whatever sync the connection is at: the caller
/// decides whether losing the removal matters.
fn remove_rows(conn: &Connection, url: &str) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    tx.execute("DELETE FROM plugins WHERE url = ?1", params![url])?;
    tx.execute(
        "DELETE FROM plugin_storage WHERE namespace = ?1",
        params![url],
    )?;
    tx.commit()
}

/// An installed plugin a store move carries: its url now, and the one under the new base.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct StoreMove {
    pub(crate) name: String,
    pub(crate) from: String,
    pub(crate) to: String,
}

/// The enabled plugins served under `from_base`, ASCII case aside (`tidaluna://` lowercases the
/// url it carries). Leaves out a plugin whose new url is taken, and a disabled one: declining a
/// move disables its plugins; the question is not asked again.
pub(crate) fn pending_store_move(
    conn: &Connection,
    from_base: &str,
    to_base: &str,
) -> rusqlite::Result<Vec<StoreMove>> {
    let (from_base, to_base) = (
        from_base.trim_end_matches('/'),
        to_base.trim_end_matches('/'),
    );
    let prefix = format!("{from_base}/");
    let mut moves = Vec::new();
    let mut stmt =
        conn.prepare("SELECT url, name FROM plugins WHERE installed = 1 AND enabled = 1")?;
    for row in stmt.query_map([], |row| Ok((row.get::<_, String>(0)?, row.get(1)?)))? {
        let (url, name) = row?;
        let Some(rest) = url
            .get(..prefix.len())
            .filter(|head| head.eq_ignore_ascii_case(&prefix))
            .map(|_| &url[prefix.len()..])
        else {
            continue;
        };
        let to = format!("{to_base}/{rest}");
        let taken: bool = conn.query_row(
            "SELECT EXISTS (SELECT 1 FROM plugins WHERE url = ?1)",
            params![to],
            |row| row.get(0),
        )?;
        if !taken {
            moves.push(StoreMove {
                name,
                from: url,
                to,
            });
        }
    }
    Ok(moves)
}

/// Moves each plugin with its storage, all or none: a url taken since `pending_store_move` fails
/// the whole move rather than overwrite that plugin.
pub(crate) fn apply_store_move(conn: &Connection, moves: &[StoreMove]) -> rusqlite::Result<()> {
    let tx = conn.unchecked_transaction()?;
    for m in moves {
        tx.execute(
            "UPDATE plugins SET url = ?2 WHERE url = ?1",
            params![m.from, m.to],
        )?;
        tx.execute(
            "UPDATE plugin_storage SET namespace = ?2 WHERE namespace = ?1",
            params![m.from, m.to],
        )?;
    }
    tx.commit()
}

pub(crate) fn enable(conn: &mut Connection, url: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE plugins SET enabled = 1 WHERE url = ?1",
        params![url],
    )?;
    Ok(())
}

/// The user turns the plugin off, on the disk before this returns: a disable a power cut took back
/// would run the plugin again at the next launch, and its native grants are still valid.
pub(crate) fn disable(conn: &mut Connection, url: &str) -> rusqlite::Result<()> {
    let _stable = Stable::begin(conn);
    clear_enabled(conn, url)
}

/// A load that failed turns the flag off again, on the routine sync: a flag a power cut brings
/// back only makes the next launch try the load and fail the same way.
pub(crate) fn disable_failed(conn: &mut Connection, url: &str) -> rusqlite::Result<()> {
    clear_enabled(conn, url)
}

fn clear_enabled(conn: &Connection, url: &str) -> rusqlite::Result<()> {
    conn.execute(
        "UPDATE plugins SET enabled = 0 WHERE url = ?1",
        params![url],
    )?;
    Ok(())
}

/// `Ok(false)` once the plugin is off or gone; a read that failed is an `Err`, not a disable.
pub(crate) fn is_enabled(conn: &mut Connection, url: &str) -> rusqlite::Result<bool> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT enabled FROM plugins WHERE url = ?1 AND installed = 1",
        params![url],
        |row| row.get::<_, i32>(0),
    )
    .optional()
    .map(|flag| flag.is_some_and(|flag| flag != 0))
}

/// Get the plugin name for a given URL.
pub(crate) fn get_name_by_url(conn: &mut Connection, url: &str) -> Option<String> {
    conn.query_row(
        "SELECT name FROM plugins WHERE url = ?1",
        params![url],
        |row| row.get(0),
    )
    .ok()
}

/// The manifest of the installed plugin named `name`, `None` when there is no such row. A read
/// that fails is an `Err`, never an empty manifest.
pub(crate) fn manifest_of(
    conn: &mut Connection,
    name: &PluginName,
) -> rusqlite::Result<Option<String>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT manifest FROM plugins WHERE name = ?1 AND installed = 1",
        params![name.as_str()],
        |row| row.get(0),
    )
    .optional()
}

pub(crate) struct EnabledPlugin {
    pub url: String,
    pub name: String,
    pub code: String,
    pub manifest: String,
}

/// An enabled plugin whose stored manifest or code could not be read, damaged or missing.
pub(crate) struct UnreadablePlugin {
    pub url: String,
    pub name: String,
    pub why: String,
}

/// What a load pass finds among the enabled plugins.
#[derive(Default)]
pub(crate) struct EnabledRows {
    pub plugins: Vec<EnabledPlugin>,
    pub unreadable: Vec<UnreadablePlugin>,
}

/// The plugins a load pass injects. `Err` when the list cannot be read, never an empty one: a pass
/// on nothing would vouch for every plugin it never tried. A row that does not decode is skipped;
/// manifests and code are read one plugin at a time, a damaged one ending any read past it.
pub(crate) fn collect_enabled_code(conn: &mut Connection) -> rusqlite::Result<EnabledRows> {
    let mut listed: Vec<(String, String)> = Vec::new();
    {
        let mut stmt = conn.prepare(
            "SELECT url, name FROM plugins WHERE installed = 1 AND enabled = 1 ORDER BY rowid",
        )?;
        let mut rows = stmt.query([])?;
        while let Some(row) = rows.next()? {
            if let (Ok(url), Ok(name)) = (row.get(0), row.get(1)) {
                listed.push((url, name));
            }
        }
    }
    let mut read_plugin = conn.prepare(
        "SELECT p.manifest, c.code FROM plugins p JOIN plugin_code c ON c.url = p.url
         WHERE p.url = ?1",
    )?;
    let mut found = EnabledRows::default();
    for (url, name) in listed {
        match read_plugin.query_row([&url], |row| Ok((row.get(0)?, row.get(1)?))) {
            Ok((manifest, code)) => found.plugins.push(EnabledPlugin {
                url,
                name,
                code,
                manifest,
            }),
            Err(e) => found.unreadable.push(UnreadablePlugin {
                url,
                name,
                why: e.to_string(),
            }),
        }
    }
    Ok(found)
}

/// The urls of the enabled plugins with stored code, in `collect_enabled_code`'s order, without
/// reading it.
pub(crate) fn enabled_urls(conn: &mut Connection) -> Vec<String> {
    let mut stmt = match conn.prepare(
        "SELECT p.url FROM plugins p JOIN plugin_code c ON c.url = p.url
         WHERE p.installed = 1 AND p.enabled = 1 ORDER BY p.rowid",
    ) {
        Ok(s) => s,
        Err(e) => {
            crate::vprintln!("[PLUGINS] Failed to query enabled plugin urls: {e}");
            return Vec::new();
        }
    };
    match stmt.query_map([], |row| row.get(0)) {
        Ok(rows) => rows.filter_map(|r| r.ok()).collect(),
        Err(e) => {
            crate::vprintln!("[PLUGINS] Failed to query enabled plugin urls: {e}");
            Vec::new()
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/fixture.rs"]
mod fixture;
