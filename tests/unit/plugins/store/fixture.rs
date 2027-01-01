//! The store and the rows that the tests of `src/plugins/store/` share, attached once to its `mod.rs`
//! by `#[path]`.

use super::init_schema;
use crate::plugins::name::PluginName;
use rusqlite::{Connection, params};

pub(super) fn mem() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    init_schema(&mut conn).expect("init schema");
    conn
}

pub(super) fn name(raw: &str) -> PluginName {
    PluginName::parse(raw).unwrap()
}

/// A row as an older build could have written it, name unchecked.
pub(super) fn stored_row(conn: &mut Connection, url: &str, raw_name: &str, manifest: &str) {
    conn.execute(
        "INSERT INTO plugins (url, name, manifest, hash, enabled, installed)
         VALUES (?1, ?2, ?3, 'h', 1, 1)",
        params![url, raw_name, manifest],
    )
    .unwrap();
    conn.execute(
        "INSERT INTO plugin_code (url, content_hash, code) VALUES (?1, 'ch', 'code')",
        params![url],
    )
    .unwrap();
}

/// A manifest whose plugin depends on `names`.
pub(super) fn needs(names: &[&str]) -> String {
    let dependencies: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({ "name": name, "storeUrl": "https://s" }))
        .collect();
    serde_json::json!({ "luna": { "dependencies": dependencies } }).to_string()
}

/// Stores `raw_name` at `https://s/<raw_name>`, depending on `needed`.
pub(super) fn stored_needing(conn: &mut Connection, raw_name: &str, needed: &[&str]) {
    let url = format!("https://s/{raw_name}");
    stored_row(conn, &url, raw_name, &needs(needed));
}

pub(super) fn storage_rows(conn: &Connection, url: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM plugin_storage WHERE namespace = ?1",
        params![url],
        |row| row.get(0),
    )
    .unwrap()
}
