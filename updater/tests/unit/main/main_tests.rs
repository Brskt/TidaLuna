//! Tests for `updater/src/main.rs`, attached to it by `#[path]`.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;

use updater_contract::journal::{self, Found, Journal, JournalState, Landed, Resolution};
use updater_contract::{
    FileEntry, JOURNAL_FILE, JOURNAL_TMP, MANIFEST_FILE, STAGING_DIR, TARGET, manifest_asset_name,
    sha256_file,
};

use super::{
    Args, Manifest, Verified, close_resolved, commit_update, finish_committed, plan_updates,
    settle_earlier_journal, undo_failed_apply,
};

/// Stage `files` for `version` and return its manifest as the helper would have verified it.
fn stage(app_dir: &Path, version: &str, files: &[(&str, &[u8])]) -> Verified {
    let staging = app_dir.join(STAGING_DIR);
    fs::create_dir_all(&staging).unwrap();
    let mut entries = BTreeMap::new();
    for (name, body) in files {
        let path = staging.join(name);
        fs::write(&path, body).unwrap();
        entries.insert(
            (*name).to_owned(),
            FileEntry {
                sha256: sha256_file(&path).unwrap(),
                size: body.len() as u64,
            },
        );
    }
    let manifest = Manifest {
        version: version.into(),
        min_version: "0.0.0".into(),
        target: TARGET.into(),
        files: entries,
        sandbox_protocol_required: None,
        delta_from: None,
    };
    let bytes = serde_json::to_vec_pretty(&manifest).unwrap();
    Verified { manifest, bytes }
}

fn args_for(app_dir: &Path, verified: &Verified) -> Args {
    Args {
        pid: 0,
        version: verified.manifest.version.clone(),
        app_dir: app_dir.to_path_buf(),
        skip_download: true,
    }
}

fn apply(app_dir: &Path, verified: &Verified) {
    apply_owing(app_dir, verified, Vec::new());
}

fn apply_owing(app_dir: &Path, verified: &Verified, owed: Vec<String>) {
    let staging = app_dir.join(STAGING_DIR);
    let plan = plan_updates(app_dir, verified, &staging)
        .unwrap()
        .owing(owed, &verified.manifest);
    let (committed, _) = commit_update(&args_for(app_dir, verified), &staging, &plan).unwrap();
    assert!(matches!(committed.resolve(app_dir), Resolution::Done));
    journal::discard(app_dir).unwrap();
    fs::remove_dir_all(&staging).unwrap();
}

/// Stage `first` and `b.bin` with the staged manifest in place. `apply_failing` removes `b.bin`
/// after planning; the apply then installs `first` and fails on `b.bin`.
fn stage_failing(app_dir: &Path, first: (&str, &[u8])) -> Verified {
    let verified = stage(app_dir, "2.0.0", &[first, ("b.bin", b"b")]);
    let staging = app_dir.join(STAGING_DIR);
    fs::write(staging.join(manifest_asset_name()), &verified.bytes).unwrap();
    verified
}

fn apply_failing(app_dir: &Path, verified: &Verified, owed: Vec<String>) {
    let staging = app_dir.join(STAGING_DIR);
    let plan = plan_updates(app_dir, verified, &staging)
        .unwrap()
        .owing(owed, &verified.manifest);
    fs::remove_file(staging.join("b.bin")).unwrap();
    assert!(commit_update(&args_for(app_dir, verified), &staging, &plan).is_err());
}

#[test]
fn a_failed_apply_leaves_no_spent_staging_and_pays_what_it_carried() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("old.bin.bak"), b"leftover").unwrap();
    let verified = stage_failing(app_dir, ("a.bin", b"a"));

    apply_failing(app_dir, &verified, vec!["old.bin.bak".into()]);
    let Found::Journal(pending) = journal::read(app_dir) else {
        panic!("no journal after a failed apply");
    };
    assert_eq!(pending.carried, ["old.bin.bak"]);

    undo_failed_apply(app_dir, &app_dir.join(STAGING_DIR));
    assert!(
        !app_dir.join(STAGING_DIR).exists(),
        "the spent staging stayed"
    );
    assert!(!app_dir.join(JOURNAL_FILE).exists());
    assert!(!app_dir.join("a.bin").exists());
    assert!(
        !app_dir.join("old.bin.bak").exists(),
        "the carried debt was lost"
    );
}

#[test]
fn an_apply_that_fails_before_any_move_keeps_its_staging() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    // A stale backup that cannot be deleted stops the apply before its journal.
    fs::create_dir_all(app_dir.join("a.bin.bak/inside")).unwrap();
    let verified = stage_failing(app_dir, ("a.bin", b"a"));
    let staging = app_dir.join(STAGING_DIR);
    let plan = plan_updates(app_dir, &verified, &staging).unwrap();
    assert!(commit_update(&args_for(app_dir, &verified), &staging, &plan).is_err());

    undo_failed_apply(app_dir, &staging);
    assert!(staging.join(manifest_asset_name()).exists());
    assert!(staging.join("b.bin").exists());
}

/// The undo puts the old leftover back over the file this release shipped; the carried debt then
/// deletes it.
#[test]
fn an_undone_apply_still_owes_a_debt_its_release_would_have_shipped() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("a-owed.bin"), b"leftover").unwrap();
    let verified = stage_failing(app_dir, ("a-owed.bin", b"shipped"));

    apply_failing(app_dir, &verified, vec!["a-owed.bin".into()]);
    undo_failed_apply(app_dir, &app_dir.join(STAGING_DIR));
    assert!(!app_dir.join("a-owed.bin").exists(), "the leftover stayed");
}

#[test]
fn a_debt_this_release_ships_survives_the_apply() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("keep.bin"), b"same").unwrap();
    fs::write(app_dir.join("gone.bin"), b"obsolete").unwrap();
    let verified = stage(
        app_dir,
        "2.0.0",
        &[("keep.bin", b"same"), ("new.bin", b"n")],
    );

    apply_owing(
        app_dir,
        &verified,
        vec!["keep.bin".into(), "gone.bin".into()],
    );
    assert!(
        app_dir.join("keep.bin").exists(),
        "a shipped file was deleted"
    );
    assert!(!app_dir.join("gone.bin").exists());
}

#[test]
fn an_earlier_journal_with_leftovers_hands_them_over() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::create_dir_all(app_dir.join("obsolete/inside")).unwrap();
    let committed = Journal::debt("1.0.0", vec!["obsolete".into()]);
    fs::write(
        app_dir.join(JOURNAL_FILE),
        serde_json::to_vec(&committed).unwrap(),
    )
    .unwrap();

    assert_eq!(settle_earlier_journal(app_dir).unwrap(), ["obsolete"]);
    assert!(app_dir.join(JOURNAL_FILE).exists());
}

/// A pending journal a dead helper left is undone, and what it carried is paid.
#[test]
fn an_earlier_pending_journal_pays_what_it_carried() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("old.bin.bak"), b"leftover").unwrap();
    let mut pending = Journal::debt("2.0.0", Vec::new());
    pending.state = JournalState::Pending;
    pending.carried = vec!["old.bin.bak".into()];
    fs::write(
        app_dir.join(JOURNAL_FILE),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();

    assert!(settle_earlier_journal(app_dir).unwrap().is_empty());
    assert!(!app_dir.join("old.bin.bak").exists());
    assert!(!app_dir.join(JOURNAL_FILE).exists());
}

/// A committed journal whose name may not survive a power cut deletes nothing: the backups it
/// names are what an undo would need if the pending one came back.
#[test]
fn a_committed_journal_not_flushed_is_left_whole_for_the_app() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("due.bin"), b"due").unwrap();
    let debt = Journal::debt("2.0.0", vec!["due.bin".into()]);
    fs::write(
        app_dir.join(JOURNAL_FILE),
        serde_json::to_vec(&debt).unwrap(),
    )
    .unwrap();

    let not_flushed = Landed::NameNotFlushed(io::Error::other("flush refused"));
    assert_eq!(finish_committed(app_dir, &debt, not_flushed), ["due.bin"]);
    assert!(app_dir.join("due.bin").exists() && app_dir.join(JOURNAL_FILE).exists());

    assert!(finish_committed(app_dir, &debt, Landed::Durable).is_empty());
    assert!(!app_dir.join("due.bin").exists() && !app_dir.join(JOURNAL_FILE).exists());
}

#[test]
fn a_debt_not_written_is_handed_on_and_the_pending_journal_kept() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    fs::write(app_dir.join("old.bin.bak"), b"leftover").unwrap();
    let mut pending = Journal::debt("2.0.0", Vec::new());
    pending.state = JournalState::Pending;
    pending.carried = vec!["old.bin.bak".into()];
    fs::write(
        app_dir.join(JOURNAL_FILE),
        serde_json::to_vec(&pending).unwrap(),
    )
    .unwrap();
    // A folder where the temp journal goes makes the next write fail.
    fs::create_dir_all(app_dir.join(JOURNAL_TMP).join("inside")).unwrap();

    assert_eq!(close_resolved(app_dir, &pending, &[]), ["old.bin.bak"]);
    assert!(app_dir.join("old.bin.bak").exists());
    assert!(matches!(
        journal::read(app_dir),
        Found::Journal(j) if j.state == JournalState::Pending
    ));
}

/// An installed manifest that listed itself puts `manifest.json` among the files the new one
/// drops; the apply writes it, then must not delete it.
#[test]
fn the_manifest_an_old_release_listed_survives_the_apply() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    let base = stage(
        app_dir,
        "1.0.0",
        &[(MANIFEST_FILE, b"listed"), ("core.bin", b"v1")],
    );
    fs::write(app_dir.join(MANIFEST_FILE), &base.bytes).unwrap();
    fs::write(app_dir.join("core.bin"), b"v1").unwrap();
    fs::remove_dir_all(app_dir.join(STAGING_DIR)).unwrap();

    let second = stage(app_dir, "2.0.0", &[("core.bin", b"v2")]);
    apply(app_dir, &second);
    assert_eq!(fs::read(app_dir.join(MANIFEST_FILE)).unwrap(), second.bytes);
}

#[test]
fn plan_updates_refuses_a_staged_file_whose_hash_differs_from_the_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    let verified = stage(app_dir, "2.0.0", &[("lib.bin", b"signed")]);
    fs::write(app_dir.join(STAGING_DIR).join("lib.bin"), b"tampered").unwrap();

    let err = plan_updates(app_dir, &verified, &app_dir.join(STAGING_DIR))
        .err()
        .unwrap();
    assert!(err.to_string().contains("hash mismatch"), "got: {err}");
}

/// The installed manifest follows each update, written from the signed bytes and never from a
/// staged copy: a file one update adds and a later one drops is then deleted, where a manifest
/// left at the install's version never listed it.
#[test]
fn a_file_one_update_adds_and_the_next_drops_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    let base = stage(app_dir, "1.0.0", &[("core.bin", b"v1")]);
    fs::write(app_dir.join(MANIFEST_FILE), &base.bytes).unwrap();
    fs::write(app_dir.join("core.bin"), b"v1").unwrap();
    fs::remove_dir_all(app_dir.join(STAGING_DIR)).unwrap();

    let second = stage(
        app_dir,
        "2.0.0",
        &[("core.bin", b"v2"), ("a.bin", b"added")],
    );
    fs::write(app_dir.join(STAGING_DIR).join(MANIFEST_FILE), b"unsigned").unwrap();
    apply(app_dir, &second);
    assert_eq!(fs::read(app_dir.join(MANIFEST_FILE)).unwrap(), second.bytes);
    assert!(app_dir.join("a.bin").exists());

    let third = stage(app_dir, "3.0.0", &[("core.bin", b"v3")]);
    apply(app_dir, &third);
    assert!(!app_dir.join("a.bin").exists(), "the dropped file stayed");
}

/// A manifest that lists itself still gives one journal entry for it: two would share a backup.
#[test]
fn the_installed_manifest_gets_one_entry_even_when_the_manifest_lists_it() {
    let dir = tempfile::tempdir().unwrap();
    let app_dir = dir.path();
    let verified = stage(
        app_dir,
        "2.0.0",
        &[(MANIFEST_FILE, b"listed"), ("a.bin", b"a")],
    );

    let plan = plan_updates(app_dir, &verified, &app_dir.join(STAGING_DIR)).unwrap();
    let entries = plan
        .steps
        .iter()
        .filter(|s| s.path == MANIFEST_FILE)
        .count();
    assert_eq!(entries, 1);
}
