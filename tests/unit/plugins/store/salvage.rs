//! Tests for `src/plugins/store/salvage.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::name::PluginName;
use crate::plugins::store::{
    enable, install, mark_ever_dispatched, pending_reset, record_salvage, recorded_resets,
    storage_set,
};
use crate::settings::fixture::{
    blind_index, damage_overflow_chain, restore_root_page, ruin_table_leaf,
};

fn put(conn: &Connection, url: &str, name: &str, manifest: &str, code: &str) {
    let name = PluginName::parse(name).unwrap();
    install(conn, url, &name, manifest, code, "h").unwrap();
}

/// SQLite refuses to delete a row whose overflow chain is broken. What still reads goes over row
/// for row, each plugin left out is named, and its stored values stay for a reinstall.
#[test]
fn a_salvage_keeps_what_reads_and_names_each_plugin_it_leaves_out() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugins.db");
    let mut conn = Connection::open(&path).unwrap();
    super::super::init_schema(&mut conn).unwrap();
    // B's code and D's manifest exceed a page: each lives in an overflow chain damage can break.
    put(&conn, "https://b/B", "B", "{}", &"B".repeat(200_000));
    put(&conn, "https://a/A", "A", "{}", "code a");
    enable(&mut conn, "https://a/A").unwrap();
    mark_ever_dispatched(&mut conn, "https://a/A").unwrap();
    storage_set(&mut conn, "https://a/A", "k", "a").unwrap();
    put(&conn, "https://d/D", "D", &"M".repeat(200_000), "code d");
    storage_set(&mut conn, "https://d/D", "k", "d").unwrap();
    put(&conn, "https://e/E", "E", "{}", "code e");
    conn.execute(
        "UPDATE plugin_code SET code = 'altered' WHERE url = 'https://e/E'",
        [],
    )
    .unwrap();
    // An earlier repair the page has not told of yet.
    let earlier = Discarded {
        url: "https://z/Z".to_string(),
        name: Some("Z".to_string()),
        reason: Discard::CodeAltered,
    };
    record_salvage(&conn, "/earlier/copy", &[earlier], true).unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(conn);
    damage_overflow_chain(&path, b'B');
    damage_overflow_chain(&path, b'M');

    let damaged = Connection::open(&path).unwrap();
    let mut out = Connection::open_in_memory().unwrap();
    let salvage = salvage_into(&damaged, &mut out).unwrap();

    assert!(salvage.complete);
    assert_eq!(salvage.kept, 1);
    let left: Vec<(&str, &Discard)> = salvage
        .discarded
        .iter()
        .map(|d| (d.url.as_str(), &d.reason))
        .collect();
    assert!(
        matches!(
            left[..],
            [
                ("https://b/B", Discard::CodeUnreadable(_)),
                ("https://d/D", Discard::RowUnreadable(_)),
                ("https://e/E", Discard::CodeAltered),
            ]
        ),
        "{left:?}"
    );
    let kept: (i64, String, i64, i64) = out
        .query_row(
            "SELECT rowid, name, enabled, ever_dispatched FROM plugins",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
        )
        .unwrap();
    // The rowid is kept too: it orders the load.
    assert_eq!(kept, (2, "A".to_string(), 1, 1));
    let stored: Vec<(String, String)> = out
        .prepare("SELECT namespace, value FROM plugin_storage ORDER BY namespace")
        .unwrap()
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
        .unwrap()
        .collect::<rusqlite::Result<_>>()
        .unwrap();
    assert_eq!(
        stored,
        [
            ("https://a/A".to_string(), "a".to_string()),
            ("https://d/D".to_string(), "d".to_string()),
        ]
    );
    assert_eq!(recorded_resets(&out).unwrap(), ["/earlier/copy"]);
    let told = pending_reset(&out).unwrap().unwrap();
    assert!(told.salvaged);
    assert!(told.incomplete, "the earlier warning survives this salvage");
    let urls: Vec<&str> = told.discarded.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(urls, ["https://z/Z"]);
}

fn checkpoint_and_close(conn: Connection) {
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(conn);
}

/// The walk resumes past a page that does not read. A plugin whose code row may sit on that page is
/// left out as unreadable, never as missing.
#[test]
fn a_broken_page_loses_only_its_own_rows() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugins.db");
    let mut conn = Connection::open(&path).unwrap();
    super::super::init_schema(&mut conn).unwrap();
    // Each code fills most of a page, which gives the code table an interior root.
    for n in 0..60 {
        let url = format!("https://x/p{n}");
        put(&conn, &url, &format!("p{n}"), "{}", &"c".repeat(3000));
    }
    checkpoint_and_close(conn);
    ruin_table_leaf(&path, "plugin_code", 10);

    let damaged = Connection::open(&path).unwrap();
    let readable = (1..=60)
        .filter(|rowid| {
            damaged
                .query_row(
                    "SELECT code FROM plugin_code WHERE rowid = ?1",
                    [rowid],
                    |row| row.get::<_, String>(0),
                )
                .is_ok()
        })
        .count();
    assert!(readable < 60, "the damage reached no code");
    let mut out = Connection::open_in_memory().unwrap();
    let salvage = salvage_into(&damaged, &mut out).unwrap();

    assert_eq!(salvage.kept, readable);
    assert_eq!(salvage.discarded.len(), 60 - readable);
    assert!(
        salvage
            .discarded
            .iter()
            .all(|d| matches!(d.reason, Discard::CodeUnreadable(_))),
        "{:?}",
        salvage.discarded
    );
    assert!(salvage.is_partial());
}

/// A UNIQUE index that lost its entries lets a REPLACE add a second row under one key. The newer
/// row, the one a REPLACE would have kept, goes over.
#[test]
fn a_key_stored_twice_keeps_its_newer_value() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugins.db");
    let mut conn = Connection::open(&path).unwrap();
    super::super::init_schema(&mut conn).unwrap();
    put(&conn, "https://x/p", "p", "{}", "code");
    storage_set(&mut conn, "https://x/p", "k", "old").unwrap();
    checkpoint_and_close(conn);
    blind_index(&path, "sqlite_autoindex_plugin_storage_1");
    let mut conn = Connection::open(&path).unwrap();
    storage_set(&mut conn, "https://x/p", "k", "new").unwrap();
    checkpoint_and_close(conn);

    let damaged = Connection::open(&path).unwrap();
    let rows: i64 = damaged
        .query_row(
            "SELECT count(*) FROM plugin_storage NOT INDEXED",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(rows, 2, "the blind index let a second row in");
    let mut out = Connection::open_in_memory().unwrap();
    salvage_into(&damaged, &mut out).unwrap();

    let value: String = out
        .query_row(
            "SELECT value FROM plugin_storage WHERE key = 'k'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(value, "new");
}

/// The table can read as it was before a REPLACE while its index already names the new row. The
/// salvage goes by the table: the plugin it holds goes over, whatever the index says.
#[test]
fn a_plugin_the_table_holds_goes_over_whatever_its_index_says() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("plugins.db");
    let mut conn = Connection::open(&path).unwrap();
    super::super::init_schema(&mut conn).unwrap();
    put(&conn, "https://x/p1", "p1", "{}", "code");
    put(&conn, "https://x/p2", "p2", "{}", "code");
    checkpoint_and_close(conn);
    let snapshot = dir.path().join("before.db");
    std::fs::copy(&path, &snapshot).unwrap();
    let conn = Connection::open(&path).unwrap();
    put(&conn, "https://x/p1", "p1", "{}", "code");
    checkpoint_and_close(conn);
    restore_root_page(&path, &snapshot, "plugins");

    let damaged = Connection::open(&path).unwrap();
    let mut out = Connection::open_in_memory().unwrap();
    let salvage = salvage_into(&damaged, &mut out).unwrap();

    assert_eq!(salvage.kept, 2, "{:?}", salvage.discarded);
    let p1: i64 = out
        .query_row(
            "SELECT count(*) FROM plugins WHERE url = 'https://x/p1'",
            [],
            |row| row.get(0),
        )
        .unwrap();
    assert_eq!(p1, 1);
}
