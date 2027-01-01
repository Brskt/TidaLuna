//! Tests for `src/plugins/store/schema.rs`, attached to it by `#[path]`.

use super::init_schema;
use crate::plugins::store::{content_hash, list, stored};
use rusqlite::Connection;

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
