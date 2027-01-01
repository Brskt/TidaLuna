//! Tests for `src/plugins/store/names.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::store::fixture::{mem, name, stored_row};
use crate::plugins::store::{disable, install, list, storage_get, storage_set};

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
