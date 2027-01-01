//! Tests for `src/logging/file.rs`, attached to it by `#[path]`.

use super::*;
use std::fs;

#[test]
fn prune_logs_keeps_only_the_newest() {
    let dir = tempfile::tempdir().unwrap();
    for name in [
        "console-2026-06-01_10-00-00.log",
        "console-2026-06-02_10-00-00.log",
        "console-2026-06-03_10-00-00.log",
        "console-2026-06-04_10-00-00.log",
        "console-2026-06-05_10-00-00.log",
    ] {
        fs::write(dir.path().join(name), b"x").unwrap();
    }
    // an unrelated file must be left untouched
    fs::write(dir.path().join("notes.txt"), b"keep").unwrap();

    prune_logs(dir.path(), 3);

    let mut remaining: Vec<String> = fs::read_dir(dir.path())
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    remaining.sort();
    assert_eq!(
        remaining,
        vec![
            "console-2026-06-03_10-00-00.log".to_string(),
            "console-2026-06-04_10-00-00.log".to_string(),
            "console-2026-06-05_10-00-00.log".to_string(),
            "notes.txt".to_string(),
        ]
    );
}

/// The one `console-*.log` under `<dir>/logs`, or a panic naming what was there.
fn sole_archive(dir: &Path) -> std::path::PathBuf {
    let mut found: Vec<_> = fs::read_dir(dir.join("logs"))
        .unwrap_or_else(|e| panic!("no logs dir: {e}"))
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("console-") && n.ends_with(".log"))
        })
        .collect();
    found.sort();
    assert_eq!(
        found.len(),
        1,
        "expected exactly one archive, got {found:?}"
    );
    found.remove(0)
}

#[test]
fn an_empty_slot_lets_the_leftover_be_archived() {
    // Pins that the empty-slot path really reaches the rotation, a gutted
    // `adopt_leftover` still satisfying the filled-slot test below.
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("console.log"), b"previous session\n").unwrap();

    let mut sink = None;
    adopt_leftover(dir.path(), &mut sink);

    assert!(!dir.path().join("console.log").exists());
    assert_eq!(
        fs::read_to_string(sole_archive(dir.path())).unwrap(),
        "previous session\n"
    );
}

#[test]
fn a_slot_that_already_holds_a_handle_rotates_nothing() {
    // Renaming a `console.log` this process is holding succeeds silently on both
    // platforms, and the session would then write into the archive while the
    // path no longer existed. An empty slot is what rules that out.
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.log");
    fs::write(&path, b"live session\n").unwrap();
    let open = fs::OpenOptions::new().append(true).open(&path).unwrap();

    let mut sink = Some(open);
    adopt_leftover(dir.path(), &mut sink);

    assert!(
        !dir.path().join("logs").exists(),
        "a filled slot must not rotate the file it is already writing to"
    );
    assert_eq!(fs::read_to_string(&path).unwrap(), "live session\n");
}
