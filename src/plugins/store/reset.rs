//! What the user has not been told yet of the repairs of plugins.db.

use rusqlite::{Connection, params};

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

pub(super) fn record_discarded(
    conn: &Connection,
    plugin: &DiscardedPlugin,
) -> rusqlite::Result<()> {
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
