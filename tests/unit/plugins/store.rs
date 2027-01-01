//! Tests for `src/plugins/store/mod.rs`, attached to it by `#[path]`.

use super::fixture::{mem, storage_rows, stored_row};
use super::*;
use crate::settings::fixture::{
    after_a_power_cut, assert_in_order, damage_overflow_chain, statements_of, syncs_fully,
    syncs_routinely,
};
use std::path::Path;

/// A store from before `plugin_code` keeps every code, each with its hash; a row that had none
/// gets none. Another open finds nothing left to move.
#[test]
fn a_store_from_before_plugin_code_keeps_every_code() {
    let mut conn = Connection::open_in_memory().unwrap();
    conn.execute_batch(
        "CREATE TABLE plugins (
            url TEXT PRIMARY KEY, name TEXT NOT NULL, manifest TEXT NOT NULL,
            code TEXT, hash TEXT, enabled INTEGER DEFAULT 0, installed INTEGER DEFAULT 0,
            ever_dispatched INTEGER DEFAULT 0
        );
        INSERT INTO plugins VALUES ('https://a/A', 'A', '{}', 'export const a = 1;', 'ha', 1, 1, 1);
        INSERT INTO plugins VALUES ('https://b/B', 'B', '{}', 'export const b = 2;', 'hb', 0, 1, 0);
        INSERT INTO plugins VALUES ('https://c/C', 'C', '{}', NULL, NULL, 0, 1, 0);",
    )
    .unwrap();

    init_schema(&mut conn).unwrap();
    init_schema(&mut conn).unwrap();

    for (url, code) in [
        ("https://a/A", "export const a = 1;"),
        ("https://b/B", "export const b = 2;"),
    ] {
        let kept = stored(&mut conn, url).unwrap().expect(url);
        assert_eq!(kept.code, code, "{url}");
        assert_eq!(kept.content_hash, content_hash(code), "{url}");
    }
    assert!(stored(&mut conn, "https://c/C").unwrap().is_none());
    assert_eq!(list(&mut conn).unwrap().len(), 3, "a plugin row was lost");
    let columns: Vec<String> = conn
        .prepare("SELECT name FROM pragma_table_info('plugins')")
        .unwrap()
        .query_map([], |row| row.get(0))
        .unwrap()
        .collect::<Result<_, _>>()
        .unwrap();
    assert!(!columns.iter().any(|c| c == "code"), "{columns:?}");
}

/// A plugin disabled for its name or manifest still says why on its card after the restart: the
/// reason is read off the row, not kept from the startup pass.
#[test]
fn a_listed_plugin_carries_why_it_cannot_load() {
    let mut conn = mem();
    stored_row(&mut conn, "https://a/dot", ".", "{}");
    stored_row(&mut conn, "https://b/bad", "Bad", r#"{"luna": 1}"#);
    stored_row(&mut conn, "https://c/ok", "Ok", "{}");
    let listed = list(&mut conn).unwrap();
    let reason = |url: &str| {
        listed
            .iter()
            .find(|p| p.url == url)
            .unwrap()
            .load_error
            .clone()
    };
    assert!(reason("https://a/dot").is_some_and(|r| r.contains("\".\"")));
    assert!(reason("https://b/bad").is_some_and(|r| r.contains("luna")));
    assert_eq!(reason("https://c/ok"), None);
}

/// A read that fails is not a disable: the restart that asks would unload a running plugin.
#[test]
fn a_failed_read_of_the_enabled_flag_is_an_error() {
    let mut conn = mem();
    assert!(
        !is_enabled(&mut conn, "https://a/Foo").unwrap(),
        "an absent row is off"
    );
    let mut bare = Connection::open_in_memory().unwrap();
    assert!(
        is_enabled(&mut bare, "https://a/Foo").is_err(),
        "a failed read was folded"
    );
}

/// A store move carries the enabled plugins under the old base, whatever the case of their url,
/// with their storage. A disabled one, another store's plugin and its storage stay.
#[test]
fn a_store_move_carries_enabled_plugins_and_their_storage() {
    let mut conn = mem();
    let (foo, bar, baz) = (
        "https://Old.example/store/Foo",
        "https://old.example/store/Bar",
        "https://other.example/store/Baz",
    );
    stored_row(&mut conn, foo, "Foo", "{}");
    stored_row(&mut conn, bar, "Bar", "{}");
    stored_row(&mut conn, baz, "Baz", "{}");
    disable(&mut conn, bar).unwrap();
    storage_set(&mut conn, foo, "k", "foo").unwrap();
    storage_set(&mut conn, baz, "k", "baz").unwrap();

    let moves =
        pending_store_move(&conn, "https://old.example/store/", "https://new.example").unwrap();
    let moved = "https://new.example/Foo";
    assert_eq!(
        moves,
        [StoreMove {
            name: "Foo".to_string(),
            from: foo.to_string(),
            to: moved.to_string(),
        }]
    );
    apply_store_move(&conn, &moves).unwrap();

    assert!(
        is_enabled(&mut conn, moved).unwrap(),
        "the moved plugin lost its flag"
    );
    assert_eq!(storage_get(&mut conn, moved, "k").as_deref(), Some("foo"));
    assert!(
        stored(&mut conn, moved).unwrap().is_some(),
        "the moved plugin lost its code"
    );
    assert_eq!(
        storage_rows(&conn, foo),
        0,
        "storage left under the old url"
    );
    assert!(
        !is_enabled(&mut conn, bar).unwrap(),
        "the disabled plugin moved"
    );
    assert_eq!(storage_get(&mut conn, baz, "k").as_deref(), Some("baz"));
    assert!(is_enabled(&mut conn, baz).unwrap());
}

// What a plugin's switch-off or removal waits for.

const URL: &str = "https://plugins.example/a";

/// A database in a file, with a log like the app's: an in-memory one has nothing to sync.
fn file_conn(dir: &Path) -> Connection {
    let mut conn = Connection::open(dir.join("plugins.db")).unwrap();
    init_schema(&mut conn).unwrap();
    conn
}

fn seed(conn: &mut Connection, url: &str, name: &str) {
    let name = crate::plugins::name::PluginName::parse(name).unwrap();
    install(conn, url, &name, "{}", "code", "hash").unwrap();
    enable(conn, url).unwrap();
    storage_set(conn, url, "k", "v").unwrap();
}

/// How many plugin, code and storage rows `conn` holds.
fn rows(conn: &Connection) -> (i64, i64, i64) {
    let count = |table: &str| {
        conn.query_row(&format!("SELECT count(*) FROM {table}"), [], |row| {
            row.get(0)
        })
        .unwrap()
    };
    (
        count("plugins"),
        count("plugin_code"),
        count("plugin_storage"),
    )
}

/// A second transaction would pass `assert_in_order`, which only finds the first of each.
fn assert_one_transaction(statements: &[String]) {
    for keyword in ["begin", "commit"] {
        let count = statements
            .iter()
            .filter(|sql| sql.starts_with(keyword))
            .count();
        assert_eq!(count, 1, "{keyword} ran {count} times: {statements:?}");
    }
}

#[test]
fn disabling_a_plugin_is_written_under_a_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = file_conn(dir.path());
    seed(&mut conn, URL, "a");
    let statements = statements_of(&mut conn, |c| disable(c, URL).unwrap());
    assert_in_order(
        &statements,
        &[
            &syncs_fully,
            &|sql| sql.starts_with("update plugins set enabled = 0"),
            &syncs_routinely,
        ],
    );
    let left = collect_enabled_code(&mut conn).unwrap();
    assert!(left.plugins.is_empty() && left.unreadable.is_empty());
}

/// A plugin whose manifest or code is damaged comes back unreadable, and the plugins after it
/// still load. One read over every row stopped at the damage and dropped them without a word.
#[test]
fn a_damaged_plugin_spares_the_plugins_after_it() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = file_conn(dir.path());
    for (url, name) in [
        ("https://a/A", "A"),
        ("https://b/B", "B"),
        ("https://c/C", "C"),
        ("https://d/D", "D"),
    ] {
        stored_row(&mut conn, url, name, "{}");
    }
    // Larger than a page, each lives in an overflow chain that damage can break.
    conn.execute(
        "UPDATE plugin_code SET code = ?1 WHERE url = 'https://b/B'",
        params!["B".repeat(200_000)],
    )
    .unwrap();
    conn.execute(
        "UPDATE plugins SET manifest = ?1 WHERE url = 'https://d/D'",
        params!["M".repeat(200_000)],
    )
    .unwrap();
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    drop(conn);
    let path = dir.path().join("plugins.db");
    damage_overflow_chain(&path, b'B');
    damage_overflow_chain(&path, b'M');

    let rows = collect_enabled_code(&mut Connection::open(&path).unwrap()).unwrap();
    let loaded: Vec<&str> = rows.plugins.iter().map(|p| p.url.as_str()).collect();
    let unreadable: Vec<&str> = rows.unreadable.iter().map(|p| p.url.as_str()).collect();
    assert_eq!(loaded, ["https://a/A", "https://c/C"]);
    assert_eq!(unreadable, ["https://b/B", "https://d/D"]);
}

#[test]
fn uninstalling_a_plugin_is_one_commit_under_a_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = file_conn(dir.path());
    seed(&mut conn, URL, "a");
    let statements = statements_of(&mut conn, |c| uninstall(c, URL).unwrap());
    assert_in_order(
        &statements,
        &[
            &syncs_fully,
            &|sql| sql.starts_with("begin"),
            &|sql| sql.starts_with("delete from plugins where"),
            &|sql| sql.starts_with("delete from plugin_storage"),
            &|sql| sql.starts_with("commit"),
            &syncs_routinely,
        ],
    );
    assert_one_transaction(&statements);
    assert_eq!(rows(&conn), (0, 0, 0));
}

#[test]
fn uninstalling_every_plugin_is_one_commit_under_a_full_sync() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = file_conn(dir.path());
    seed(&mut conn, URL, "a");
    seed(&mut conn, "https://plugins.example/b", "b");
    let statements = statements_of(&mut conn, |c| uninstall_all(c).unwrap());
    assert_in_order(
        &statements,
        &[
            &syncs_fully,
            &|sql| sql.starts_with("begin"),
            &|sql| sql.starts_with("delete from plugins"),
            &|sql| sql.starts_with("delete from plugin_storage"),
            &|sql| sql.starts_with("commit"),
            &syncs_routinely,
        ],
    );
    assert_one_transaction(&statements);
    assert_eq!(rows(&conn), (0, 0, 0));
}

#[test]
fn a_power_cut_never_leaves_a_plugin_half_removed() {
    let dir = tempfile::tempdir().unwrap();
    let mut conn = file_conn(dir.path());
    conn.pragma_update(None, "wal_autocheckpoint", 0).unwrap();
    seed(&mut conn, URL, "a");
    conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |_| Ok(()))
        .unwrap();
    uninstall(&mut conn, URL).unwrap();

    let wal_len = std::fs::metadata(dir.path().join("plugins.db-wal"))
        .unwrap()
        .len();
    let page_size: i64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get(0))
        .unwrap();
    // Cuts are tried on the log's frame boundaries (a 32-byte header, then 24 + one page each).
    let frame = 24 + page_size as u64;
    let cuts: Vec<u64> = std::iter::once(0)
        .chain(
            (0..)
                .map(|n| 32 + n * frame)
                .take_while(|&end| end <= wal_len),
        )
        .collect();
    assert!(cuts.len() > 2, "the removal wrote no frame: {wal_len}");
    for kept in cuts {
        let cut = after_a_power_cut(dir.path(), "plugins.db", kept);
        let state = rows(&cut);
        assert!(
            state == (1, 1, 1) || state == (0, 0, 0),
            "a cut at {kept} of {wal_len} bytes left a half-removed plugin: {state:?}"
        );
    }
    assert_eq!(
        rows(&after_a_power_cut(dir.path(), "plugins.db", 0)),
        (1, 1, 1)
    );
    assert_eq!(
        rows(&after_a_power_cut(dir.path(), "plugins.db", wal_len)),
        (0, 0, 0)
    );
}
