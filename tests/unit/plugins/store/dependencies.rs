//! Tests for `src/plugins/store/dependencies.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::store::fixture::{mem, stored_needing, stored_row};

/// A row that cannot be read may be a dependant: the scan fails on it instead of skipping it, or
/// its library could be disabled or removed. The plugin's own row is left out of the scan, or a
/// damaged plugin could never be removed.
#[test]
fn an_unreadable_row_blocks_the_dependants_scan_but_not_its_own() {
    let lib = "https://a/lib";
    let dep = "https://b/dep";
    let needs_lib = r#"{"luna":{"dependencies":[{"name":"lib","storeUrl":"https://a"}]}}"#;
    let damage = |conn: &mut Connection, url: &str| {
        conn.execute(
            "UPDATE plugins SET manifest = CAST(x'ff7b7d' AS TEXT) WHERE url = ?1",
            params![url],
        )
        .unwrap();
    };

    let mut conn = mem();
    stored_row(&mut conn, lib, "lib", "{}");
    stored_row(&mut conn, dep, "dep", needs_lib);
    assert_eq!(find_dependants(&mut conn, "lib").unwrap(), ["dep"]);
    damage(&mut conn, dep);
    assert!(find_dependants(&mut conn, "lib").is_err());
    assert!(find_enabled_dependants(&mut conn, "lib").is_err());

    let mut conn = mem();
    stored_row(&mut conn, lib, "lib", "{}");
    damage(&mut conn, lib);
    assert_eq!(
        find_dependants(&mut conn, "lib").unwrap(),
        Vec::<String>::new()
    );
}

/// A store can hold a cycle from before updates refused one. Its members must not hold each other,
/// or none could ever be removed; a plugin outside it still holds the one it needs.
#[test]
fn plugins_of_a_stored_cycle_do_not_hold_each_other() {
    let mut conn = mem();
    stored_needing(&mut conn, "A", &["B"]);
    stored_needing(&mut conn, "B", &["C"]);
    stored_needing(&mut conn, "C", &["A"]);
    stored_needing(&mut conn, "Outside", &["A"]);

    assert_eq!(find_dependants(&mut conn, "A").unwrap(), ["Outside"]);
    assert!(find_dependants(&mut conn, "B").unwrap().is_empty());
}
