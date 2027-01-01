//! The version of a plugin the store holds: an install or an update writes one, a rollback puts the
//! previous one back.

use super::dependencies::{Unmet, check_dependencies_satisfied, dependency_cycle};
use super::names::is_name_taken;
use crate::plugins::name::PluginName;
use rusqlite::{Connection, params};

/// The `hash` a Luna plugin build writes into its manifest: esbuild's output hash, xxHash64 of
/// the `.mjs` bytes, little-endian, in base64 without padding.
pub(crate) fn content_hash(code: &str) -> String {
    use base64::Engine as _;
    let digest = twox_hash::XxHash64::oneshot(0, code.as_bytes());
    base64::engine::general_purpose::STANDARD_NO_PAD.encode(digest.to_le_bytes())
}

/// One version of a plugin, manifest and code together: a new manifest alone is a new version.
pub(crate) fn version_token(manifest: &str, content_hash: &str) -> String {
    self::content_hash(&format!("{manifest}\0{content_hash}"))
}

/// Store a plugin in the DB as installed but NOT enabled.
/// Activation happens separately via the `plugin.enable` IPC handler.
/// Returns an error if another installed plugin already has this name, in any case, at a
/// different URL, or if the plugin closes a dependency cycle.
pub(crate) fn install(
    conn: &Connection,
    url: &str,
    name: &PluginName,
    manifest: &str,
    code: &str,
    hash: &str,
) -> Result<(), String> {
    if is_name_taken(conn, name, url).map_err(|e| format!("DB error: {e}"))? {
        return Err(format!(
            "Plugin '{name}' already installed at a different URL. Uninstall it first."
        ));
    }
    if let Some(cycle) =
        dependency_cycle(conn, name.as_str(), manifest).map_err(|e| format!("DB error: {e}"))?
    {
        return Err(format!("Dependency cycle: {cycle}"));
    }
    let write = || {
        conn.execute(
            "INSERT OR REPLACE INTO plugins (url, name, manifest, hash, enabled, installed)
             VALUES (?1, ?2, ?3, ?4, 0, 1)",
            params![url, name.as_str(), manifest, hash],
        )?;
        // After its row: the replace above cascades onto the previous code. A plain insert
        // fails rather than run first and have that cascade take it.
        conn.execute(
            "INSERT INTO plugin_code (url, content_hash, code) VALUES (?1, ?2, ?3)",
            params![url, content_hash(code), code],
        )
    };
    write().map_err(|e| format!("DB error: {e}"))?;
    Ok(())
}

/// An installed plugin as stored, the base an update compares the source against.
pub(crate) struct StoredPlugin {
    pub name: String,
    pub manifest: String,
    pub code: String,
    /// [`content_hash`] of `code`, written with it.
    pub content_hash: String,
    /// [`version_token`] of a version of this url that failed to start and was rolled back.
    pub refused: Option<String>,
}

/// `Ok(None)` for a url with no installed row; a read that failed is an `Err`, not an uninstall.
pub(crate) fn stored(conn: &mut Connection, url: &str) -> rusqlite::Result<Option<StoredPlugin>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT p.name, p.manifest, c.code, c.content_hash, r.token
         FROM plugins p JOIN plugin_code c ON c.url = p.url
         LEFT JOIN plugin_refused r ON r.url = p.url
         WHERE p.url = ?1 AND p.installed = 1",
        params![url],
        |row| {
            Ok(StoredPlugin {
                name: row.get(0)?,
                manifest: row.get(1)?,
                code: row.get(2)?,
                content_hash: row.get(3)?,
                refused: row.get(4)?,
            })
        },
    )
    .optional()
}

/// The url of every stored code, which the transpile cache keeps the files of. It precedes the
/// code in its row: no overflow chain is read, and a damaged code cannot end the list.
pub(crate) fn stored_urls(conn: &Connection) -> rusqlite::Result<Vec<String>> {
    let mut stmt = conn.prepare("SELECT url FROM plugin_code")?;
    stmt.query_map([], |row| row.get(0))?.collect()
}

/// What a live-reload tick checks the source against, read without the code.
pub(crate) struct StoredVersion {
    pub manifest: String,
    pub content_hash: String,
    pub hash: Option<String>,
}

/// [`stored`] less the code: `Ok(None)` for a url with no installed row.
pub(crate) fn stored_version(
    conn: &mut Connection,
    url: &str,
) -> rusqlite::Result<Option<StoredVersion>> {
    use rusqlite::OptionalExtension as _;
    conn.query_row(
        "SELECT p.manifest, c.content_hash, p.hash
         FROM plugins p JOIN plugin_code c ON c.url = p.url
         WHERE p.url = ?1 AND p.installed = 1",
        params![url],
        |row| {
            Ok(StoredVersion {
                manifest: row.get(0)?,
                content_hash: row.get(1)?,
                hash: row.get(2)?,
            })
        },
    )
    .optional()
}

#[derive(Debug, PartialEq)]
pub(crate) enum UpdateOutcome {
    Updated,
    UpToDate,
    /// The source now declares another name: the data dir, the trust rows and the dependants all
    /// hang on the name, which only a reinstall may change.
    Renamed {
        stored: String,
    },
    /// Uninstalled while the source was being fetched.
    Gone,
    /// An enabled plugin whose new version needs plugins that are not enabled.
    MissingDependencies(Vec<String>),
    /// The new version is part of this dependency cycle.
    DependencyCycle(String),
    /// The dependencies of the new version could not be read.
    Unverified(String),
}

/// Swaps an installed plugin's manifest and code for a new version, keeping `enabled` and
/// `ever_dispatched`, which `install`'s replace resets. Compares text, not the hash: the hash
/// covers the code only, and a new manifest alone (its dependencies) is an update too.
pub(crate) fn update(
    conn: &mut Connection,
    url: &str,
    name: &str,
    manifest: &str,
    code: &str,
    hash: &str,
) -> rusqlite::Result<UpdateOutcome> {
    let row = conn.query_row(
        "SELECT p.name, p.manifest, c.code, p.enabled
         FROM plugins p JOIN plugin_code c ON c.url = p.url
         WHERE p.url = ?1 AND p.installed = 1",
        params![url],
        |row| {
            Ok((
                row.get::<_, String>(0)?,
                row.get::<_, String>(1)?,
                row.get::<_, String>(2)?,
                row.get::<_, i32>(3)? != 0,
            ))
        },
    );
    let (stored_name, stored_manifest, stored_code, enabled) = match row {
        Ok(row) => row,
        Err(rusqlite::Error::QueryReturnedNoRows) => return Ok(UpdateOutcome::Gone),
        Err(e) => return Err(e),
    };
    if stored_name != name {
        return Ok(UpdateOutcome::Renamed {
            stored: stored_name,
        });
    }
    if stored_manifest == manifest && stored_code == code {
        return Ok(UpdateOutcome::UpToDate);
    }
    // A plugin that is off is checked too: in a cycle, it could never be turned on again.
    if let Some(cycle) = dependency_cycle(conn, name, manifest)? {
        return Ok(UpdateOutcome::DependencyCycle(cycle));
    }
    if enabled && let Err(unmet) = check_dependencies_satisfied(conn, manifest) {
        return Ok(match unmet {
            Unmet::Missing(missing) => UpdateOutcome::MissingDependencies(missing),
            Unmet::Unreadable(why) => UpdateOutcome::Unverified(why),
        });
    }
    let tx = conn.transaction()?;
    // The version replaced here comes back if this one fails to start. A version already kept
    // stays: the one replaced now never started, which proves nothing.
    tx.execute(
        "INSERT OR IGNORE INTO plugin_previous (url, hash, content_hash, manifest, code)
         SELECT p.url, p.hash, c.content_hash, p.manifest, c.code
         FROM plugins p JOIN plugin_code c ON c.url = p.url WHERE p.url = ?1",
        params![url],
    )?;
    tx.execute("DELETE FROM plugin_refused WHERE url = ?1", params![url])?;
    tx.execute(
        "UPDATE plugins SET manifest = ?3, hash = ?4
         WHERE url = ?1 AND name = ?2 AND installed = 1",
        params![url, name, manifest, hash],
    )?;
    tx.execute(
        "UPDATE plugin_code SET content_hash = ?2, code = ?3 WHERE url = ?1",
        params![url, content_hash(code), code],
    )?;
    tx.commit()?;
    Ok(UpdateOutcome::Updated)
}

/// The version that failed to start and was rolled back.
#[derive(Debug, PartialEq)]
pub(crate) struct FailedVersion {
    pub manifest: String,
    pub hash: Option<String>,
    pub token: String,
}

#[derive(Debug, PartialEq)]
pub(crate) enum RollbackOutcome {
    /// The previous version is the stored one again; the failed one is refused.
    Restored(FailedVersion),
    /// No version was kept: the stored one never replaced another, or already started once.
    NothingKept,
    /// The stored code is not the one that failed: another update wrote since.
    Superseded,
    /// The previous version cannot be stored back, for this reason.
    Blocked(String),
    Gone,
}

/// Puts back the version an update replaced, when the code that failed (`ran`, its
/// [`content_hash`]) is still the stored one. The `enabled` flag stays as the user set it.
pub(crate) fn rollback(
    conn: &mut Connection,
    url: &str,
    ran: &str,
) -> rusqlite::Result<RollbackOutcome> {
    use rusqlite::OptionalExtension as _;
    let tx = conn.transaction()?;
    let Some((name, manifest, hash, enabled, stored_hash)) = tx
        .query_row(
            "SELECT p.name, p.manifest, p.hash, p.enabled, c.content_hash
             FROM plugins p JOIN plugin_code c ON c.url = p.url
             WHERE p.url = ?1 AND p.installed = 1",
            params![url],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, i32>(3)? != 0,
                    row.get::<_, String>(4)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(RollbackOutcome::Gone);
    };
    if stored_hash != ran {
        return Ok(RollbackOutcome::Superseded);
    }
    let Some((previous_hash, previous_content_hash, previous_manifest, previous_code)) = tx
        .query_row(
            "SELECT hash, content_hash, manifest, code FROM plugin_previous WHERE url = ?1",
            params![url],
            |row| {
                Ok((
                    row.get::<_, Option<String>>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                ))
            },
        )
        .optional()?
    else {
        return Ok(RollbackOutcome::NothingKept);
    };
    // The guards `update` applies to a manifest it stores.
    if let Some(cycle) = dependency_cycle(&tx, &name, &previous_manifest)? {
        return Ok(RollbackOutcome::Blocked(format!(
            "it is part of a dependency cycle: {cycle}"
        )));
    }
    if enabled && let Err(unmet) = check_dependencies_satisfied(&tx, &previous_manifest) {
        return Ok(RollbackOutcome::Blocked(match unmet {
            Unmet::Missing(missing) => format!(
                "it needs plugins that are not enabled: {}",
                missing.join(", ")
            ),
            Unmet::Unreadable(why) => format!("its dependencies could not be read: {why}"),
        }));
    }
    tx.execute(
        "UPDATE plugins SET manifest = ?2, hash = ?3 WHERE url = ?1",
        params![url, previous_manifest, previous_hash],
    )?;
    tx.execute(
        "UPDATE plugin_code SET content_hash = ?2, code = ?3 WHERE url = ?1",
        params![url, previous_content_hash, previous_code],
    )?;
    tx.execute("DELETE FROM plugin_previous WHERE url = ?1", params![url])?;
    let token = version_token(&manifest, &stored_hash);
    tx.execute(
        "INSERT OR REPLACE INTO plugin_refused (url, token) VALUES (?1, ?2)",
        params![url, token],
    )?;
    tx.commit()?;
    Ok(RollbackOutcome::Restored(FailedVersion {
        manifest,
        hash,
        token,
    }))
}

/// The stored version started: the one it replaced is no longer kept. Only while the code
/// that started (`ran`) is still the stored one, or a later update would lose its fallback.
pub(crate) fn clear_previous(conn: &Connection, url: &str, ran: &str) -> rusqlite::Result<()> {
    conn.execute(
        "DELETE FROM plugin_previous WHERE url = ?1
         AND EXISTS (SELECT 1 FROM plugin_code WHERE url = ?1 AND content_hash = ?2)",
        params![url, ran],
    )
    .map(drop)
}

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/version.rs"]
mod tests;
