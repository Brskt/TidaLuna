//! Tests for `src/plugins/store/storage.rs`, attached to it by `#[path]`.

use super::*;
use crate::plugins::store::fixture::{mem, name, storage_rows, stored_row};
use crate::plugins::store::{disable, enable, install, uninstall};

const TINY: StorageLimits = StorageLimits {
    max_value_bytes: 8,
    max_key_bytes: 4,
    max_namespace_keys: 2,
    max_namespace_bytes: 10,
};

#[test]
fn quota_rejects_an_oversized_value_or_key() {
    for (key, value, limit) in [("k", "123456789", "per-value"), ("toolong", "v", "per-key")] {
        let mut conn = mem();
        let err = enforce_storage_quota(&mut conn, "ns", key, value, &TINY).unwrap_err();
        assert!(err.contains(limit), "key {key:?}: got: {err}");
    }
}

#[test]
fn quota_caps_namespace_key_count_but_allows_replace() {
    let mut conn = mem();
    stored_row(&mut conn, "ns", "Ns", "{}");
    storage_set(&mut conn, "ns", "a", "1").expect("seed a");
    storage_set(&mut conn, "ns", "b", "2").expect("seed b");
    // A new third key exceeds the 2-key limit...
    let err = enforce_storage_quota(&mut conn, "ns", "c", "3", &TINY).unwrap_err();
    assert!(err.contains("key limit"), "got: {err}");
    // ...but replacing an existing key adds no key; it is allowed.
    enforce_storage_quota(&mut conn, "ns", "a", "9", &TINY).expect("replace allowed");
}

#[test]
fn quota_caps_namespace_byte_total() {
    let mut conn = mem();
    stored_row(&mut conn, "ns", "Ns", "{}");
    storage_set(&mut conn, "ns", "a", "12345").expect("seed"); // 5 bytes, cap 10
    // A new key pushing the namespace total to 11 bytes is rejected...
    let err = enforce_storage_quota(&mut conn, "ns", "b", "123456", &TINY).unwrap_err();
    assert!(err.contains("byte limit"), "got: {err}");
    // ...exactly at the cap (5 + 5 = 10) is allowed.
    enforce_storage_quota(&mut conn, "ns", "b", "12345", &TINY).expect("at cap allowed");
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
