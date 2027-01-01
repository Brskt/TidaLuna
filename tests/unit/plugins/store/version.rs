//! Tests for `src/plugins/store/version.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::store::fixture::{mem, name, needs, stored_needing, stored_row};
use crate::plugins::store::{disable, uninstall};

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
