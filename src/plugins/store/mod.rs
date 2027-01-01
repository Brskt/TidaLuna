use super::name::PluginName;
use crate::db::Stable;
use rusqlite::{Connection, params};

mod dependencies;
mod names;
mod reset;
mod salvage;
mod schema;
mod storage;
mod store_move;
mod version;

pub(crate) use dependencies::{
    LunaMeta, Unmet, check_dependencies_satisfied, dependency_names, find_dependants,
    find_enabled_dependants, parse_luna_meta,
};
pub(crate) use names::{case_twin_installed, dedup_same_name};
pub(crate) use reset::{
    DiscardedPlugin, PluginsReset, acknowledge_resets, pending_reset, record_reset, recorded_resets,
};
pub(crate) use salvage::{Salvage, record_salvage, salvage_into};
pub(crate) use schema::init_schema;
pub(crate) use storage::{storage_del, storage_get, storage_keys, storage_set};
pub(crate) use store_move::{StoreMove, apply_store_move, pending_store_move};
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
