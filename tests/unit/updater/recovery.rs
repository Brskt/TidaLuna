//! Tests for `src/updater/recovery.rs`, attached to it by `#[path]`.

use std::fs;

use super::super::types::{Journal, JournalFile};
use super::{apply_journal, recover_in};
use crate::frontend::dir::{DirOrigin, FrontendDir};
use crate::frontend::fixture::write_front;
use crate::frontend::load::{FrontendError, load};

fn journal(state: &str, files: Vec<JournalFile>) -> Journal {
    Journal {
        version: "9.9.9-test".into(),
        state: state.into(),
        files,
        deleted_files: Vec::new(),
    }
}

fn jfile(path: &str, backup: &str, is_new: bool) -> JournalFile {
    JournalFile {
        path: path.into(),
        backup: backup.into(),
        is_new,
    }
}

/// The journal is unsigned on-disk state: a path or backup climbing out of the app dir must
/// neither delete nor rename the file it reaches, in rollback and in cleanup. One row per guard.
#[test]
fn a_journal_entry_that_leaves_the_app_dir_touches_nothing_outside_it() {
    for (guard, state, entry) in [
        (
            "the rollback delete of a new file",
            "pending",
            jfile("../outside.txt", "", true),
        ),
        (
            "the rollback rename of a backup",
            "pending",
            jfile("app.bin", "../outside.txt", false),
        ),
        (
            "the cleanup delete of a backup",
            "committed",
            jfile("app.bin", "../outside.txt", false),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path().join("app");
        fs::create_dir(&app_dir).unwrap();
        let outside = root.path().join("outside.txt");
        fs::write(&outside, b"keep me").unwrap();

        apply_journal(&app_dir, &journal(state, vec![entry]));

        assert!(outside.exists(), "{guard} reached a file outside app_dir");
        assert!(
            !app_dir.join("app.bin").exists(),
            "{guard} pulled a file into app_dir"
        );
    }
}

#[test]
fn pending_rollback_restores_safe_backup() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path().join("app");
    fs::create_dir(&app_dir).unwrap();
    fs::write(app_dir.join("app.bin"), b"new-broken").unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old-good").unwrap();

    apply_journal(
        &app_dir,
        &journal("pending", vec![jfile("app.bin", "app.bin.bak", false)]),
    );

    assert_eq!(fs::read(app_dir.join("app.bin")).unwrap(), b"old-good");
    assert!(!app_dir.join("app.bin.bak").exists());
}

#[test]
fn pending_rollback_removes_new_file() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path().join("app");
    fs::create_dir(&app_dir).unwrap();
    fs::write(app_dir.join("added.bin"), b"brand-new").unwrap();

    apply_journal(
        &app_dir,
        &journal("pending", vec![jfile("added.bin", "", true)]),
    );

    assert!(!app_dir.join("added.bin").exists());
}

#[test]
fn a_rolled_back_update_leaves_a_front_that_loads() {
    // The updater swaps `frontend.json` before the exe. An update interrupted in between leaves
    // the running exe beside the next version's front, which the version check refuses.
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let front = app_dir.join("frontend");
    fs::create_dir(&front).unwrap();
    write_front(&front, env!("CARGO_PKG_VERSION"));
    fs::rename(front.join("frontend.json"), front.join("frontend.json.bak")).unwrap();
    fs::write(front.join("frontend.json"), "{\"version\":\"9.9.9-test\"}").unwrap();
    let journal = journal(
        "pending",
        vec![jfile(
            "frontend/frontend.json",
            "frontend/frontend.json.bak",
            false,
        )],
    );
    let journal_path = app_dir.join(".update-journal.json");
    fs::write(&journal_path, serde_json::to_string(&journal).unwrap()).unwrap();
    let dir = FrontendDir {
        path: front,
        origin: DirOrigin::Shipped,
    };
    assert!(matches!(
        load(&dir),
        Err(FrontendError::VersionMismatch { .. })
    ));

    recover_in(app_dir);

    assert!(load(&dir).is_ok(), "the rolled back front loads");
    assert!(!journal_path.exists(), "the journal is resolved");
}

#[test]
fn committed_cleanup_removes_safe_backup() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path().join("app");
    fs::create_dir(&app_dir).unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();

    apply_journal(
        &app_dir,
        &journal("committed", vec![jfile("app.bin", "app.bin.bak", false)]),
    );

    assert!(!app_dir.join("app.bin.bak").exists());
}

/// An app started while the updater applies finds a pending journal. Rolled back then, the updater
/// renames over files put back, and the journal its own failure would need is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_journal_its_updater_still_holds_is_left_to_it_and_a_dead_ones_is_rolled_back() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let journal_path = app_dir.join(".update-journal.json");
    let staging = app_dir.join(".update-staging");
    fs::create_dir(&staging).unwrap();
    fs::write(app_dir.join("app.bin"), b"new").unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    let pending = journal("pending", vec![jfile("app.bin", "app.bin.bak", false)]);
    fs::write(&journal_path, serde_json::to_vec(&pending).unwrap()).unwrap();

    let updater = super::super::install_lock::try_acquire_in(app_dir)
        .unwrap()
        .expect("no other updater holds this folder");
    assert!(
        super::recover_at(app_dir).is_err(),
        "the app recovered from an apply still running"
    );
    assert!(journal_path.exists() && staging.exists());
    assert_eq!(fs::read(app_dir.join("app.bin")).unwrap(), b"new");

    drop(updater);
    assert!(super::recover_at(app_dir).is_ok());
    assert!(
        !journal_path.exists(),
        "a dead updater's journal outlived the recovery"
    );
    assert_eq!(
        fs::read(app_dir.join("app.bin")).unwrap(),
        b"old",
        "a dead updater's apply was not rolled back"
    );
}
