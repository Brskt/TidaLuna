//! Tests for `src/ui/module_capture/epoch.rs`, attached to it by `#[path]`.

use super::fnv1a64;
use std::path::Path;

#[test]
fn the_rewrite_epoch_hash_is_fnv1a_over_the_parts_joined() {
    // The published FNV-1a 64 vector for "a": the constant is the algorithm it claims to be.
    assert_eq!(fnv1a64(&["a"]), 0xaf63_dc4c_8601_ec8c);
    // Parts hash as one string: splitting a file's text differently cannot move the epoch.
    assert_eq!(fnv1a64(&["ab", "c"]), fnv1a64(&["a", "bc"]));
    // Any byte of difference moves it, which is the whole contract with the service worker cache.
    assert_ne!(fnv1a64(&["tap_saga_put"]), fnv1a64(&["tap_saga_pUt"]));
}

/// A rewrite file left out of the hash could change without dropping the worker cache, and nothing
/// would tell. `epoch.rs` alone has no part in a rewrite.
#[test]
fn every_rewrite_file_is_in_the_epoch() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/ui/module_capture");
    let epoch = std::fs::read_to_string(dir.join("epoch.rs")).unwrap();
    let left_out: Vec<String> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "epoch.rs")
        .filter(|name| !epoch.contains(&format!("include_str!(\"{name}\")")))
        .collect();
    assert!(left_out.is_empty(), "not hashed: {left_out:?}");
}
