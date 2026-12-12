//! Tests for `src/util/staged_file.rs`, attached to it by `#[path]`.

use super::*;

/// What a hard kill leaves: the staged file outlives the process that would have renamed it, and
/// its lock went with that process.
#[test]
fn a_sweep_takes_back_a_staged_file_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    let (_, staged) = stage_in(dir.path()).unwrap().keep().unwrap();
    let legacy = dir.path().join(".tmpAbC123");
    let tokens = dir.path().join("auth_tokens.json");
    for path in [&legacy, &tokens] {
        std::fs::write(path, b"{}").unwrap();
    }

    sweep_staged(dir.path());

    assert!(!staged.exists(), "a staged file outlived the sweep");
    assert!(
        !legacy.exists(),
        "a file staged before the prefix outlived the sweep"
    );
    assert!(tokens.exists(), "the sweep took a file that is not staged");
}

/// Another instance's save in flight: deleted, its rename fails and the save is lost. Its lock is
/// the only thing a sweep can tell it by, whoever holds the instance lock.
#[test]
fn a_staged_file_its_writer_still_holds_survives_a_sweep() {
    let dir = tempfile::tempdir().unwrap();
    let live = stage_in(dir.path()).unwrap();

    sweep_staged(dir.path());

    assert!(
        live.path().exists(),
        "the sweep took a file still being written"
    );
}

/// Windows: a lock over the data bars every other reader of the renamed file while the writer's
/// handle lives (os error 33), which `persist` hands back open.
#[test]
fn a_renamed_file_reads_while_its_writer_still_holds_it() {
    use std::io::Write;
    let dir = tempfile::tempdir().unwrap();
    let dest = dir.path().join("saved.json");
    let mut staged = stage_in(dir.path()).unwrap();
    staged.write_all(b"{}").unwrap();
    let _held = staged.persist(&dest).unwrap();

    assert_eq!(std::fs::read(&dest).expect("the renamed file"), b"{}");
}
