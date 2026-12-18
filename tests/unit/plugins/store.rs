//! Tests for `src/plugins/store/mod.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::name::PluginName;
use crate::settings::fixture::{
    after_a_power_cut, assert_in_order, damage_overflow_chain, statements_of, syncs_fully,
    syncs_routinely,
};
use std::path::Path;

pub(super) fn mem() -> Connection {
    let mut conn = Connection::open_in_memory().expect("open in-memory db");
    init_schema(&mut conn).expect("init schema");
    conn
}

fn name(raw: &str) -> PluginName {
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

/// A reinstall replaces the plugin's row, which cascades onto its code: the new code must be the
/// one left, not none.
#[test]
fn a_reinstall_keeps_the_new_code() {
    let mut conn = mem();
    let url = "https://a/Foo";
    install(&conn, url, &name("Foo"), "{}", "old", "h1").unwrap();
    install(&conn, url, &name("Foo"), "{}", "new", "h2").unwrap();
    let kept = stored(&mut conn, url)
        .unwrap()
        .expect("the reinstall lost the plugin's code");
    assert_eq!(kept.code, "new");
    assert_eq!(kept.content_hash, content_hash("new"));
}

/// Windows and macOS give `Foo` and `foo` one data dir: the second would read and write the
/// first one's files.
#[test]
fn a_name_installed_in_another_case_is_taken() {
    let conn = mem();
    install(&conn, "https://a/Foo", &name("Foo"), "{}", "c", "h").unwrap();
    let refused = install(&conn, "https://b/foo", &name("foo"), "{}", "c", "h");
    assert!(refused.is_err(), "a second plugin named foo was installed");
    install(&conn, "https://a/Foo", &name("Foo"), "{}", "c2", "h2")
        .expect("reinstalling the same url is an update, not a clash");
}

#[test]
fn a_pair_installed_before_the_case_rule_is_found() {
    let mut conn = mem();
    stored_row(&mut conn, "https://a/Foo", "Foo", "{}");
    stored_row(&mut conn, "https://b/foo", "foo", "{}");
    stored_row(&mut conn, "https://c/Bar", "Bar", "{}");
    assert!(case_twin_installed(&mut conn, &name("foo")).unwrap());
    assert!(case_twin_installed(&mut conn, &name("Foo")).unwrap());
    assert!(!case_twin_installed(&mut conn, &name("Bar")).unwrap());
}

/// Neither name check has a unique column behind it: a failed read must be an error, never "no",
/// or a case twin could install and share one data dir.
#[test]
fn a_failed_read_of_the_name_checks_is_an_error() {
    let mut bare = Connection::open_in_memory().unwrap();
    assert!(is_name_taken(&bare, &name("Foo"), "https://a/Foo").is_err());
    assert!(case_twin_installed(&mut bare, &name("Foo")).is_err());
}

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

/// A manifest whose plugin depends on `names`.
fn needs(names: &[&str]) -> String {
    let dependencies: Vec<_> = names
        .iter()
        .map(|name| serde_json::json!({ "name": name, "storeUrl": "https://s" }))
        .collect();
    serde_json::json!({ "luna": { "dependencies": dependencies } }).to_string()
}

/// Stores `raw_name` at `https://s/<raw_name>`, depending on `needed`.
fn stored_needing(conn: &mut Connection, raw_name: &str, needed: &[&str]) {
    let url = format!("https://s/{raw_name}");
    stored_row(conn, &url, raw_name, &needs(needed));
}

/// The author of a library decides what it depends on: naming one of its own dependants closes a
/// cycle, and no plugin of a cycle loads at startup. A library that is off is refused the same.
#[test]
fn an_update_cannot_close_a_dependency_cycle() {
    let url = "https://s/Lib";
    for (needed, cycle) in [
        ("A", "Lib -> A -> Lib"),
        ("B", "Lib -> B -> A -> Lib"),
        ("Lib", "Lib -> Lib"),
    ] {
        let mut conn = mem();
        stored_needing(&mut conn, "Lib", &[]);
        stored_needing(&mut conn, "A", &["Lib"]);
        stored_needing(&mut conn, "B", &["A"]);
        disable(&mut conn, url).unwrap();

        let outcome = update(&mut conn, url, "Lib", &needs(&[needed]), "code", "h2");
        assert_eq!(
            outcome.unwrap(),
            UpdateOutcome::DependencyCycle(cycle.into())
        );
        let kept = stored(&mut conn, url).unwrap().unwrap();
        assert_eq!(kept.manifest, needs(&[]), "{cycle}");
    }
}

/// A plugin can be installed after the one that names it: its own manifest then closes the cycle.
#[test]
fn an_install_cannot_close_a_dependency_cycle() {
    let mut conn = mem();
    stored_needing(&mut conn, "A", &["Lib"]);
    let url = "https://s/Lib";
    assert!(install(&conn, url, &name("Lib"), &needs(&["A"]), "c", "h").is_err());
    assert!(stored(&mut conn, url).unwrap().is_none());
    install(&conn, url, &name("Lib"), "{}", "c", "h").expect("no cycle without the dependency");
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

/// Whether `url` still has its row and the storage value `seeded` put there.
fn kept(conn: &mut Connection, url: &str) -> bool {
    list(conn).unwrap().iter().any(|p| p.url == url)
        && storage_get(conn, url, "k").as_deref() == Some("v")
}

fn seeded(conn: &mut Connection, url: &str, raw_name: &str, manifest: &str) {
    stored_row(conn, url, raw_name, manifest);
    storage_set(conn, url, "k", "v").unwrap();
}

/// Older builds stored "unknown" for every manifest that named nothing, and an empty name is no
/// name either: two such rows are two different plugins, and neither may be deleted with its data.
#[test]
fn two_plugins_sharing_a_stand_in_name_are_both_kept() {
    let cases = [
        ("unknown", r#"{"main":"x.mjs"}"#, "{}"),
        ("", r#"{"name":""}"#, r#"{"name":""}"#),
    ];
    for (stored, manifest_a, manifest_b) in cases {
        let mut conn = mem();
        seeded(&mut conn, "https://a/x", stored, manifest_a);
        seeded(&mut conn, "https://b/y", stored, manifest_b);
        assert!(dedup_same_name(&mut conn).is_empty(), "{stored:?}");
        assert!(kept(&mut conn, "https://a/x"), "{stored:?}");
        assert!(kept(&mut conn, "https://b/y"), "{stored:?}");
    }
}

/// Two rows whose manifests both declare one name cannot both load: they would share its module
/// prefix and its data dir. The enabled one stays, whatever the name, "unknown" included.
#[test]
fn a_name_two_manifests_declare_is_collapsed_to_the_enabled_one() {
    for declared in ["Same", "unknown"] {
        let mut conn = mem();
        let manifest = format!(r#"{{"name":"{declared}"}}"#);
        seeded(&mut conn, "https://a/p", declared, &manifest);
        seeded(&mut conn, "https://b/p", declared, &manifest);
        disable(&mut conn, "https://b/p").unwrap();
        assert_eq!(
            dedup_same_name(&mut conn),
            vec![("https://b/p".to_string(), declared.to_string())],
            "{declared}"
        );
        assert!(kept(&mut conn, "https://a/p"), "{declared}");
        assert!(
            !list(&mut conn)
                .unwrap()
                .iter()
                .any(|p| p.url == "https://b/p"),
            "{declared}"
        );
        assert_eq!(
            storage_get(&mut conn, "https://b/p", "k"),
            None,
            "{declared}"
        );
    }
}

/// `enabled` plays no part: a plugin just disabled still writes from its `onUnload`.
#[test]
fn an_installed_plugin_writes_whether_or_not_it_is_enabled() {
    let mut conn = mem();
    let url = "https://a/Foo";
    install(&conn, url, &name("Foo"), "{}", "c", "h").unwrap();
    storage_set(&mut conn, url, "k", "v").expect("installed, not enabled");
    enable(&mut conn, url).unwrap();
    storage_set(&mut conn, url, "k", "v2").expect("installed, enabled");
    disable(&mut conn, url).unwrap();
    storage_set(&mut conn, url, "k", "v3").expect("installed, disabled again");
    assert_eq!(storage_get(&mut conn, url, "k").as_deref(), Some("v3"));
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

/// A new manifest alone is an update (its dependencies would go stale unseen); a source that
/// renames the plugin would take another name's data dir and trust rows, and changes nothing.
#[test]
fn an_update_takes_a_new_manifest_but_not_a_new_name() {
    let url = "https://a/Foo";
    let new_manifest = r#"{"name":"Foo","v":2}"#;
    let cases = [
        ("Foo", new_manifest, UpdateOutcome::Updated, new_manifest),
        (
            "Other",
            new_manifest,
            UpdateOutcome::Renamed {
                stored: "Foo".into(),
            },
            "{}",
        ),
    ];
    for (source_name, manifest, expected, kept) in cases {
        let mut conn = mem();
        stored_row(&mut conn, url, "Foo", "{}");
        let outcome = update(&mut conn, url, source_name, manifest, "code", "h2").unwrap();
        assert_eq!(outcome, expected, "{source_name}");
        assert_eq!(
            stored(&mut conn, url).unwrap().unwrap().manifest,
            kept,
            "{source_name}"
        );
    }
}

fn storage_rows(conn: &Connection, url: &str) -> i64 {
    conn.query_row(
        "SELECT COUNT(*) FROM plugin_storage WHERE namespace = ?1",
        params![url],
        |row| row.get(0),
    )
    .unwrap()
}

/// A write let through before the uninstall and run after it. The write checks the row in its own
/// statement and finds no plugin to write for.
#[test]
fn a_storage_write_after_uninstall_leaves_no_row() {
    let mut conn = mem();
    let url = "https://a/Foo";
    install(&conn, url, &name("Foo"), "{}", "c", "h").unwrap();
    storage_set(&mut conn, url, "k", "v").unwrap();
    uninstall(&mut conn, url).unwrap();
    assert_eq!(storage_rows(&conn, url), 0);

    let late = storage_set(&mut conn, url, "late", "v");
    assert!(
        late.is_err(),
        "a write for an uninstalled plugin was accepted"
    );
    assert_eq!(storage_rows(&conn, url), 0, "orphan plugin_storage row");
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

const FOO: &str = "https://a/Foo";

/// `Foo` at version `v`: a manifest and a code of its own.
fn version(v: u32) -> (String, String) {
    (
        format!(r#"{{"name":"Foo","version":"{v}"}}"#),
        format!("code{v}"),
    )
}

/// `Foo` updated to version `v`, its code's hash `h{v}`.
fn updated_to(conn: &mut Connection, v: u32) {
    let (manifest, code) = version(v);
    let outcome = update(conn, FOO, "Foo", &manifest, &code, &format!("h{v}")).unwrap();
    assert_eq!(outcome, UpdateOutcome::Updated);
}

/// What `Foo`'s load of version `v` ran.
fn ran(v: u32) -> String {
    content_hash(&version(v).1)
}

/// The manifest and code `Foo` has stored.
fn foo(conn: &mut Connection) -> (String, String) {
    let stored = stored(conn, FOO).unwrap().unwrap();
    (stored.manifest, stored.code)
}

fn rows_of(conn: &Connection, table: &str) -> i64 {
    conn.query_row(
        &format!("SELECT COUNT(*) FROM {table} WHERE url = ?1"),
        params![FOO],
        |row| row.get(0),
    )
    .unwrap()
}

/// An update that fails to start gives the version it replaced back, exactly, and names the failed
/// one: no launch pulls it again.
#[test]
fn a_version_that_failed_to_start_gives_back_the_one_it_replaced() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);

    let outcome = rollback(&mut conn, FOO, &ran(1)).unwrap();
    let (manifest, _) = version(1);
    let token = version_token(&manifest, &ran(1));
    assert_eq!(
        outcome,
        RollbackOutcome::Restored(FailedVersion {
            manifest,
            hash: Some("h1".into()),
            token: token.clone(),
        })
    );
    assert_eq!(foo(&mut conn), ("{}".to_string(), "code".to_string()));
    let stored = stored(&mut conn, FOO).unwrap().unwrap();
    assert_eq!(stored.content_hash, "ch");
    assert_eq!(stored.refused, Some(token));
    assert_eq!(rows_of(&conn, "plugin_previous"), 0);
}

/// An update over one that never started keeps the version before both: the last one that ran.
#[test]
fn an_update_over_an_unproven_one_keeps_the_last_version_that_ran() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);
    updated_to(&mut conn, 2);
    rollback(&mut conn, FOO, &ran(2)).unwrap();
    assert_eq!(foo(&mut conn), ("{}".to_string(), "code".to_string()));
}

/// Once a version started, the next update keeps it, not the one before.
#[test]
fn a_version_that_started_is_the_one_the_next_update_keeps() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);
    clear_previous(&conn, FOO, &ran(1)).unwrap();
    updated_to(&mut conn, 2);
    rollback(&mut conn, FOO, &ran(2)).unwrap();
    assert_eq!(foo(&mut conn), version(1));
}

/// A late failure or start of a version a newer update already replaced restores nothing and keeps
/// the fallback.
#[test]
fn a_failure_or_a_start_of_a_replaced_version_restores_nothing_and_keeps_the_fallback() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);
    updated_to(&mut conn, 2);

    assert_eq!(
        rollback(&mut conn, FOO, &ran(1)).unwrap(),
        RollbackOutcome::Superseded
    );
    clear_previous(&conn, FOO, &ran(1)).unwrap();
    assert_eq!(rows_of(&conn, "plugin_previous"), 1);
}

/// A new version from the source drops the refusal of the failed one.
#[test]
fn a_new_version_lifts_the_refusal_of_the_failed_one() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);
    rollback(&mut conn, FOO, &ran(1)).unwrap();
    updated_to(&mut conn, 2);
    assert_eq!(rows_of(&conn, "plugin_refused"), 0);
}

/// A reinstall clears the refusal, an uninstall the kept version.
#[test]
fn a_reinstall_clears_the_refusal_and_an_uninstall_the_kept_version() {
    let mut conn = mem();
    stored_row(&mut conn, FOO, "Foo", "{}");
    updated_to(&mut conn, 1);
    rollback(&mut conn, FOO, &ran(1)).unwrap();
    assert_eq!(rows_of(&conn, "plugin_refused"), 1);
    install(&conn, FOO, &name("Foo"), "{}", "code", "h").unwrap();
    assert_eq!(rows_of(&conn, "plugin_refused"), 0);

    updated_to(&mut conn, 2);
    assert_eq!(rows_of(&conn, "plugin_previous"), 1);
    uninstall(&mut conn, FOO).unwrap();
    assert_eq!(rows_of(&conn, "plugin_previous"), 0);
}
