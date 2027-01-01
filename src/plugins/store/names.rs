//! Keeping a name to one plugin, at install and among the rows already stored.

use super::remove_rows;
use crate::plugins::name::PluginName;
use rusqlite::{Connection, params};

/// Check if another installed plugin (different URL) already has this name. Case is ignored:
/// Windows and macOS give `Foo` and `foo` one data dir (each would read the other's data).
/// A failed read is an error, never "free": the table has no unique name to refuse the insert.
pub(super) fn is_name_taken(
    conn: &Connection,
    name: &PluginName,
    exclude_url: &str,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM plugins
         WHERE name = ?1 COLLATE NOCASE AND url != ?2 AND installed = 1",
        params![name.as_str(), exclude_url],
        |row| row.get::<_, i32>(0),
    )
    .map(|count| count > 0)
}

/// Another installed plugin whose name differs from `name` by case only: a pair installed before
/// `is_name_taken` ignored case. Read where a data dir is handed out, which such a pair would share.
pub(crate) fn case_twin_installed(
    conn: &mut Connection,
    name: &PluginName,
) -> rusqlite::Result<bool> {
    conn.query_row(
        "SELECT COUNT(*) FROM plugins
         WHERE name = ?1 COLLATE NOCASE AND name != ?1 AND installed = 1",
        params![name.as_str()],
        |row| row.get::<_, i32>(0),
    )
    .map(|count| count > 0)
}

/// A name the row's own manifest declares and the rule accepts. The "unknown" older builds stored
/// for a manifest that named nothing says nothing about which plugin a row is.
fn declared_name(name: &str, manifest: &str) -> bool {
    PluginName::parse(name).is_ok()
        && serde_json::from_str::<serde_json::Value>(manifest)
            .is_ok_and(|m| m["name"].as_str() == Some(name))
}

/// Deduplicate same-name plugins at startup.
/// Winner policy: prefer enabled=1 over enabled=0, then highest rowid (most recent).
/// Losers are DELETEd from both `plugins` and `plugin_storage`. Only rows that declare the
/// name take part: two plugins sharing a stand-in are two plugins, not a duplicate.
/// Returns `(url, name)` pairs of deleted duplicates.
pub(crate) fn dedup_same_name(conn: &mut Connection) -> Vec<(String, String)> {
    // Collect (name, url) pairs for losers - must finish all borrows before mutating
    let losers: Vec<(String, String)> = {
        let mut dup_stmt = match conn.prepare(
            "SELECT name FROM plugins WHERE installed = 1 GROUP BY name HAVING COUNT(*) > 1",
        ) {
            Ok(s) => s,
            Err(e) => {
                crate::vprintln!("[PLUGINS] dedup_same_name query failed: {e}");
                return Vec::new();
            }
        };
        let dup_names: Vec<String> = dup_stmt
            .query_map([], |row| row.get(0))
            .ok()
            .map(|rows| rows.filter_map(|r| r.ok()).collect())
            .unwrap_or_default();
        drop(dup_stmt);

        let mut result = Vec::new();
        for dup_name in &dup_names {
            let mut rows_stmt = match conn.prepare(
                "SELECT url, manifest FROM plugins WHERE installed = 1 AND name = ?1 ORDER BY enabled DESC, rowid DESC",
            ) {
                Ok(s) => s,
                Err(_) => continue,
            };
            let urls: Vec<String> = rows_stmt
                .query_map(params![dup_name], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
                })
                .ok()
                .map(|rows| {
                    rows.filter_map(|r| r.ok())
                        .filter(|(_, manifest)| declared_name(dup_name, manifest))
                        .map(|(url, _)| url)
                        .collect()
                })
                .unwrap_or_default();
            // Skip the winner (first), collect losers
            for loser_url in urls.into_iter().skip(1) {
                result.push((dup_name.clone(), loser_url));
            }
        }
        result
    };

    // Now mutate: delete losers
    let mut removed = Vec::new();
    for (name, url) in losers {
        // A removal lost with the tail is found again at the next launch.
        if let Err(e) = remove_rows(conn, &url) {
            crate::vprintln!("[PLUGINS] dedup: failed to remove '{name}' ({url}): {e}");
        } else {
            removed.push((url, name));
        }
    }
    removed
}

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/names.rs"]
mod tests;
