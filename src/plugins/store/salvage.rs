//! Copies what still reads out of a damaged plugins.db into a new store, one row at a time: a row
//! that does not read costs only itself, and SQLite refuses to delete a row whose overflow chain is
//! broken.

use super::DiscardedPlugin;
use super::reset::record_discarded;
use super::schema::init_schema;
use super::version::content_hash;
use rusqlite::{Connection, Row, params};
use std::collections::{BTreeMap, HashMap};

/// Why a plugin is left out of the salvaged store.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Discard {
    /// The code table was read to its end and holds no code for it.
    NoCode,
    /// Its row does not read (name, manifest or flags), or sits on a page that did not.
    RowUnreadable(String),
    CodeUnreadable(String),
    /// Its code reads, but its hash is not the one stored with it.
    CodeAltered,
}

impl Discard {
    /// The reason the page gives. The SQLite error, when there is one, goes to the log only.
    pub(crate) fn why(&self) -> &'static str {
        match self {
            Self::NoCode => "its code was missing",
            Self::RowUnreadable(_) => "its stored entry could not be read",
            Self::CodeUnreadable(_) => "its stored code could not be read",
            Self::CodeAltered => "its stored code was altered",
        }
    }

    /// A plugin no code row was listed for. Only a code table read to its end shows the code is
    /// missing; otherwise the row may sit on a page that did not read.
    fn no_code(code_listed_to_the_end: bool) -> Self {
        if code_listed_to_the_end {
            Self::NoCode
        } else {
            Self::CodeUnreadable("the code table could not be read to its end".to_string())
        }
    }
}

impl std::fmt::Display for Discard {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::RowUnreadable(e) | Self::CodeUnreadable(e) => write!(f, "{}: {e}", self.why()),
            Self::NoCode | Self::CodeAltered => f.write_str(self.why()),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Discarded {
    pub(crate) url: String,
    /// `None` when the name itself does not read.
    pub(crate) name: Option<String>,
    pub(crate) reason: Discard,
}

/// What a salvage carried over, and what it left behind.
#[derive(Debug, Default)]
pub(crate) struct Salvage {
    pub(crate) kept: usize,
    pub(crate) discarded: Vec<Discarded>,
    /// Stored values that do not read, by namespace and key. The rest of the namespace is kept.
    pub(crate) lost_storage: Vec<(String, String)>,
    /// False once part of a table did not read: rows there are lost, and some go unnamed.
    pub(crate) complete: bool,
}

impl Salvage {
    /// Whether something may be gone that `discarded` does not name: rows on a page that did not
    /// read, or stored values.
    pub(crate) fn is_partial(&self) -> bool {
        !self.complete || !self.lost_storage.is_empty()
    }
}

/// A table of the store, and the columns that identify its rows.
struct Table {
    name: &'static str,
    keys: &'static str,
}

const PLUGINS: Table = Table {
    name: "plugins",
    keys: "url",
};
const CODE: Table = Table {
    name: "plugin_code",
    keys: "url",
};
const STORAGE: Table = Table {
    name: "plugin_storage",
    keys: "namespace, key",
};
const RESET_NOTICE: Table = Table {
    name: "reset_notice",
    keys: "aside, salvaged, incomplete",
};
const RESET_DISCARDED: Table = Table {
    name: "reset_discarded",
    keys: "url, name, why",
};

/// The rows of a table that read, by rowid, and whether no page was skipped.
struct Listing<K> {
    rows: BTreeMap<i64, K>,
    complete: bool,
}

impl<K> Listing<K> {
    /// The rowid per key; where a key repeats, the highest wins: a REPLACE deletes the old row and
    /// inserts a new one with a higher rowid. Only a store move (an `UPDATE` of the key) over an
    /// index that lost entries could leave the newer row lower.
    fn newest<Q: std::hash::Hash + Eq>(&self, key: impl Fn(&K) -> Q) -> HashMap<Q, i64> {
        self.rows.iter().map(|(id, k)| (key(k), *id)).collect()
    }
}

/// Lists `table` by rowid. A page SQLite cannot step into ends a stream: the walk finds the first
/// rowid past it that a seek reaches, and streams again from there.
fn list<K>(
    conn: &Connection,
    table: &Table,
    read: impl Fn(&Row) -> rusqlite::Result<K>,
) -> Listing<K> {
    let mut listing = Listing {
        rows: BTreeMap::new(),
        complete: false,
    };
    let Ok(mut stmt) = conn.prepare(&format!(
        "SELECT rowid, {} FROM {} NOT INDEXED WHERE rowid >= ?1 ORDER BY rowid",
        table.keys, table.name
    )) else {
        return listing;
    };
    let mut complete = true;
    let mut from = i64::MIN;
    loop {
        let mut last = from;
        let Ok(mut rows) = stmt.query([from]) else {
            return listing;
        };
        loop {
            match rows.next() {
                Ok(Some(row)) => {
                    let Ok(id) = row.get::<_, i64>(0) else {
                        complete = false;
                        continue;
                    };
                    last = id;
                    match read(row) {
                        Ok(key) => {
                            listing.rows.insert(id, key);
                        }
                        Err(_) => complete = false,
                    }
                }
                Ok(None) => {
                    listing.complete = complete;
                    return listing;
                }
                Err(_) => break,
            }
        }
        complete = false;
        match first_reachable(conn, table, last) {
            Some(next) => from = next,
            None => return listing,
        }
    }
}

/// The smallest rowid above `last` from which a seek works again. Every seek above `last` up to the
/// end of the broken page fails: the step is doubled until a seek works, then halved back to the
/// first that does. A seek past the last row finds no row, which counts as working.
fn first_reachable(conn: &Connection, table: &Table, last: i64) -> Option<i64> {
    let mut seek = conn
        .prepare(&format!(
            "SELECT rowid FROM {} NOT INDEXED WHERE rowid >= ?1 ORDER BY rowid LIMIT 1",
            table.name
        ))
        .ok()?;
    let mut works = |at: i64| match seek.query_row([at], |row| row.get::<_, i64>(0)) {
        Ok(_) | Err(rusqlite::Error::QueryReturnedNoRows) => true,
        Err(_) => false,
    };
    let (mut fails, mut step) = (last, 1_i64);
    let mut works_at = loop {
        let at = fails.saturating_add(step);
        if works(at) {
            break at;
        }
        if at == i64::MAX {
            return None;
        }
        fails = at;
        step = step.saturating_mul(2);
    };
    while works_at - fails > 1 {
        let mid = fails + (works_at - fails) / 2;
        if works(mid) {
            works_at = mid;
        } else {
            fails = mid;
        }
    }
    Some(works_at)
}

/// Copies every row of `damaged` that reads into `out`, a store with no rows yet, in one
/// transaction. A plugin goes over only with its code, and only when that code matches its
/// `content_hash`. Stored values go over even when their plugin does not: a reinstall of the same
/// url finds them again. `Err` means a write to `out` failed; a failed read goes in the result.
pub(crate) fn salvage_into(
    damaged: &Connection,
    out: &mut Connection,
) -> rusqlite::Result<Salvage> {
    init_schema(out)?;
    let plugins = list(damaged, &PLUGINS, |row| row.get::<_, String>(1));
    let code = list(damaged, &CODE, |row| row.get::<_, String>(1));
    let stored = list(damaged, &STORAGE, |row| {
        Ok((row.get::<_, String>(1)?, row.get::<_, String>(2)?))
    });
    let resets = list(damaged, &RESET_NOTICE, |row| {
        Ok((
            row.get::<_, String>(1)?,
            row.get::<_, i64>(2)?,
            row.get::<_, i64>(3)?,
        ))
    });
    let left_out = list(damaged, &RESET_DISCARDED, |row| {
        Ok(DiscardedPlugin {
            url: row.get(1)?,
            name: row.get(2)?,
            why: row.get(3)?,
        })
    });
    let mut salvage = Salvage {
        complete: plugins.complete
            && code.complete
            && stored.complete
            && resets.complete
            && left_out.complete,
        ..Salvage::default()
    };
    let code_of = code.newest(String::clone);
    let newest_plugin = plugins.newest(String::clone);

    let tx = out.transaction()?;
    for (&rowid, url) in &plugins.rows {
        if newest_plugin[url] != rowid {
            continue;
        }
        let name = match damaged.query_row(
            "SELECT name FROM plugins NOT INDEXED WHERE rowid = ?1",
            params![rowid],
            |row| row.get::<_, String>(0),
        ) {
            Ok(name) => name,
            Err(e) => {
                salvage.discarded.push(Discarded {
                    url: url.clone(),
                    name: None,
                    reason: Discard::RowUnreadable(e.to_string()),
                });
                continue;
            }
        };
        let discard = |reason| Discarded {
            url: url.clone(),
            name: Some(name.clone()),
            reason,
        };
        let Some(&code_rowid) = code_of.get(url) else {
            salvage
                .discarded
                .push(discard(Discard::no_code(code.complete)));
            continue;
        };
        let row = damaged.query_row(
            "SELECT manifest, hash, enabled, installed, ever_dispatched FROM plugins NOT INDEXED
             WHERE rowid = ?1",
            params![rowid],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                    row.get::<_, Option<i64>>(3)?,
                    row.get::<_, Option<i64>>(4)?,
                ))
            },
        );
        let (manifest, manifest_hash, enabled, installed, ever_dispatched) = match row {
            Ok(row) => row,
            Err(e) => {
                salvage
                    .discarded
                    .push(discard(Discard::RowUnreadable(e.to_string())));
                continue;
            }
        };
        let (hash, code_text) = match damaged.query_row(
            "SELECT content_hash, code FROM plugin_code NOT INDEXED WHERE rowid = ?1",
            params![code_rowid],
            |row| Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?)),
        ) {
            Ok(pair) => pair,
            Err(e) => {
                salvage
                    .discarded
                    .push(discard(Discard::CodeUnreadable(e.to_string())));
                continue;
            }
        };
        if content_hash(&code_text) != hash {
            salvage.discarded.push(discard(Discard::CodeAltered));
            continue;
        }
        // The rowid goes over: it orders the load and picks the winner among same-named rows.
        tx.execute(
            "INSERT INTO plugins (rowid, url, name, manifest, hash, enabled, installed, ever_dispatched)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            params![
                rowid,
                url,
                name,
                manifest,
                manifest_hash,
                enabled.unwrap_or(0),
                installed.unwrap_or(0),
                ever_dispatched.unwrap_or(0)
            ],
        )?;
        tx.execute(
            "INSERT INTO plugin_code (url, content_hash, code) VALUES (?1, ?2, ?3)",
            params![url, hash, code_text],
        )?;
        salvage.kept += 1;
    }
    // A plugin whose row sat on a page that did not read can still be named by its code row's url.
    if !plugins.complete {
        for url in code_of
            .keys()
            .filter(|url| !newest_plugin.contains_key(*url))
        {
            salvage.discarded.push(Discarded {
                url: url.clone(),
                name: None,
                reason: Discard::RowUnreadable(
                    "its row is on a page that did not read".to_string(),
                ),
            });
        }
    }

    let newest_value = stored.newest(Clone::clone);
    for (&rowid, key) in &stored.rows {
        if newest_value[key] != rowid {
            continue;
        }
        match damaged.query_row(
            "SELECT value FROM plugin_storage NOT INDEXED WHERE rowid = ?1",
            params![rowid],
            |row| row.get::<_, String>(0),
        ) {
            Ok(value) => {
                tx.execute(
                    "INSERT INTO plugin_storage (namespace, key, value) VALUES (?1, ?2, ?3)",
                    params![key.0, key.1, value],
                )?;
            }
            Err(_) => salvage.lost_storage.push(key.clone()),
        }
    }

    // The earlier resets the page has not told of yet, and the plugins they left out.
    for (aside, salvaged, incomplete) in resets.rows.values() {
        tx.execute(
            "INSERT OR IGNORE INTO reset_notice (aside, salvaged, incomplete) VALUES (?1, ?2, ?3)",
            params![aside, salvaged, incomplete],
        )?;
    }
    for plugin in left_out.rows.values() {
        record_discarded(&tx, plugin)?;
    }
    tx.commit()?;
    Ok(salvage)
}

/// A repair that kept what still read: its copy, and each plugin it left out. Written into the
/// store that replaces the damaged one, as [`super::record_reset`] is.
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

#[cfg(test)]
#[path = "../../../tests/unit/plugins/store/salvage.rs"]
mod tests;
