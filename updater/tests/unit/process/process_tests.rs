//! Tests for `updater/src/process.rs`, attached to it by `#[path]`.

use std::fs;

use super::{Access, try_exclusive_access};

/// The test binary is running: the probe must call it in use, the one answer worth waiting out.
#[cfg(any(target_os = "windows", target_os = "linux"))]
#[test]
fn a_running_program_reads_as_in_use() {
    let exe = std::env::current_exe().unwrap();
    assert!(matches!(try_exclusive_access(&exe).unwrap(), Access::InUse));
}

/// A read-only file is no lock: the apply renames it, which succeeds, where calling it locked
/// refused the update after three retries.
#[test]
fn a_read_only_file_does_not_read_as_in_use() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("lib.bin");
    fs::write(&path, b"x").unwrap();
    let mut perms = fs::metadata(&path).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&path, perms).unwrap();

    assert!(!matches!(
        try_exclusive_access(&path).unwrap(),
        Access::InUse
    ));
}
