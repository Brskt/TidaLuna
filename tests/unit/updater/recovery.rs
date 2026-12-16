//! Tests for `src/updater/recovery.rs`, attached to it by `#[path]`.

use std::fs;

use updater_contract::journal::{Journal, JournalFile, JournalState};
use updater_contract::{ASIDE_PREFIX, JOURNAL_FILE, STAGING_DIR, manifest_asset_name};

use super::{BootHold, Stuck, recover_in, unresolved_sentence};
use crate::frontend::dir::{DirOrigin, FrontendDir};
use crate::frontend::fixture::write_front;
use crate::frontend::load::{FrontendError, load};

fn pending(files: Vec<JournalFile>) -> Journal {
    Journal {
        version: "9.9.9-test".into(),
        state: JournalState::Pending,
        files,
        deleted_files: Vec::new(),
        carried: Vec::new(),
    }
}

fn jfile(path: &str, backup: &str) -> JournalFile {
    JournalFile {
        path: path.into(),
        backup: backup.into(),
        is_new: false,
    }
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
    let journal = pending(vec![jfile(
        "frontend/frontend.json",
        "frontend/frontend.json.bak",
    )]);
    let journal_path = app_dir.join(JOURNAL_FILE);
    fs::write(&journal_path, serde_json::to_string(&journal).unwrap()).unwrap();
    let dir = FrontendDir {
        path: front,
        origin: DirOrigin::Shipped,
    };
    assert!(matches!(
        load(&dir),
        Err(FrontendError::VersionMismatch { .. })
    ));

    assert!(recover_in(app_dir).is_ok());

    assert!(load(&dir).is_ok(), "the rolled back front loads");
    assert!(!journal_path.exists(), "the journal is resolved");
}

/// A rollback that cannot put a file back leaves two versions side by side: the launch is refused
/// and the journal kept, the only record of what is left to undo.
#[test]
fn a_rollback_that_cannot_finish_refuses_the_launch_and_keeps_the_journal() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    // A rename of a file onto a non-empty folder fails on every OS.
    fs::create_dir_all(app_dir.join("app.bin/inside")).unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    let journal_path = app_dir.join(JOURNAL_FILE);
    let journal = pending(vec![jfile("app.bin", "app.bin.bak")]);
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    let Err(hold) = recover_in(app_dir) else {
        panic!("a rollback that stopped short let the launch through");
    };
    assert!(matches!(hold, BootHold::Unresolved(Stuck::Inconsistent(_))));
    assert!(journal_path.exists(), "the journal was dropped unresolved");
    let notice = hold.notice(false).unwrap();
    if cfg!(windows) {
        assert!(notice.contains("installer"), "{notice}");
    } else {
        assert!(notice.contains(JOURNAL_FILE), "{notice}");
    }
}

/// A journal from a newer build is kept, and the notice warns that dropping it can leave the
/// install mixed.
#[test]
fn a_journal_from_a_newer_build_refuses_the_launch_and_names_the_risk() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let journal_path = app_dir.join(JOURNAL_FILE);
    fs::write(
        &journal_path,
        r#"{"version":"9.9.9-test","state":"future","files":[]}"#,
    )
    .unwrap();

    let Err(hold) = recover_in(app_dir) else {
        panic!("a journal from a newer build let the launch through");
    };
    assert!(matches!(hold, BootHold::Unresolved(Stuck::Unknown)));
    assert!(journal_path.exists());
    if !cfg!(windows) {
        let notice = hold.notice(false).unwrap();
        assert!(
            notice.contains(JOURNAL_FILE) && notice.contains("mixed"),
            "{notice}"
        );
    }
}

/// Only Windows has an installer: no other notice sends the user to one. It repairs its own folder
/// alone, and the notice names the folder and the way out of a .zip copy.
#[test]
fn only_the_windows_notice_names_the_installer() {
    for cause in [
        Stuck::Unreadable("denied".into()),
        Stuck::Unknown,
        Stuck::Inconsistent("app.bin could not be put back".into()),
    ] {
        let elsewhere = unresolved_sentence(&cause, false, "/opt/F");
        assert!(!elsewhere.contains("installer"), "{elsewhere}");
        assert!(elsewhere.contains(JOURNAL_FILE), "{elsewhere}");
        assert!(elsewhere.contains("/opt/F"), "{elsewhere}");
        let windows = unresolved_sentence(&cause, true, "D:\\F");
        for named in ["installer", ".zip", "D:\\F"] {
            assert!(windows.contains(named), "{named}: {windows}");
        }
    }
}

/// A leftover keeps a committed journal past its apply, and a download made in that time puts a
/// whole staging beside it. Paying the debt later must leave that staging alone.
#[test]
fn a_journal_settled_late_leaves_the_staging_downloaded_meanwhile() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let staging = app_dir.join(STAGING_DIR);
    fs::create_dir(&staging).unwrap();
    fs::write(staging.join(manifest_asset_name()), b"{}").unwrap();
    // No OS deletes a folder as a file.
    fs::create_dir(app_dir.join("old.dll")).unwrap();
    let journal_path = app_dir.join(JOURNAL_FILE);
    let journal = Journal::debt("9.9.9-test", vec!["old.dll".into()]);
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    assert!(recover_in(app_dir).is_ok());
    assert!(journal_path.exists(), "the journal went with a leftover");

    fs::remove_dir(app_dir.join("old.dll")).unwrap();
    assert!(recover_in(app_dir).is_ok());
    assert!(!journal_path.exists(), "the settled journal stayed");
    assert!(
        staging.join(manifest_asset_name()).exists(),
        "the settling deleted the staging"
    );
}

/// A dead updater's pending journal is undone, then the debt it carried from an earlier apply is
/// paid; a file that holds out stays named in a committed journal.
#[test]
fn an_undone_journal_pays_what_it_carried() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let journal_path = app_dir.join(JOURNAL_FILE);
    fs::write(app_dir.join("old.bin.bak"), b"leftover").unwrap();
    fs::create_dir_all(app_dir.join("held/inside")).unwrap();
    let mut journal = pending(Vec::new());
    journal.carried = vec!["old.bin.bak".into(), "held".into()];
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    assert!(recover_in(app_dir).is_ok());
    // On a filesystem without a folder flush, the first launch leaves the debt to this one.
    assert!(recover_in(app_dir).is_ok());
    assert!(
        !app_dir.join("old.bin.bak").exists(),
        "the carried debt was lost"
    );
    let kept: Journal = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(kept.state, JournalState::Committed);
    assert!(kept.deleted_files.contains(&"held".to_owned()));
}

/// A launch that goes on deletes the set-aside images, with or without a journal (an installer
/// may have dropped the one naming them); a launch that exits leaves them.
#[test]
fn a_set_aside_image_is_deleted_by_every_launch_that_goes_on() {
    let leftovers = Journal::debt("9.9.9-test", vec!["held".into()]);
    for (journal, goes_on) in [
        (None, true),
        (Some(serde_json::to_string(&leftovers).unwrap()), true),
        (
            Some(r#"{"version":"9.9.9-test","state":"future","files":[]}"#.to_owned()),
            false,
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let app_dir = root.path();
        fs::create_dir_all(app_dir.join("held/inside")).unwrap();
        let aside = app_dir.join(format!("{ASIDE_PREFIX}123.0"));
        fs::write(&aside, b"image").unwrap();
        if let Some(text) = &journal {
            fs::write(app_dir.join(JOURNAL_FILE), text).unwrap();
        }

        assert_eq!(recover_in(app_dir).is_ok(), goes_on, "{journal:?}");
        assert_eq!(aside.exists(), !goes_on, "{journal:?}");
    }
}

/// A rollback onto a file that refuses replacement sets the new image aside: the install is
/// whole, this launch exits, and the next one deletes the aside and the journal.
#[cfg(windows)]
#[test]
fn a_rollback_around_a_held_file_restarts_then_cleans_up() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let journal_path = app_dir.join(JOURNAL_FILE);
    let original = app_dir.join("app.bin");
    fs::write(&original, b"new-held").unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    // std refuses a rename over a ReadOnly file as it does over a mapped image (1.100).
    let mut perms = fs::metadata(&original).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&original, perms).unwrap();
    let journal = pending(vec![jfile("app.bin", "app.bin.bak")]);
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

    assert!(matches!(recover_in(app_dir), Err(BootHold::Restored)));
    assert_eq!(fs::read(&original).unwrap(), b"old");
    let debt: Journal = serde_json::from_slice(&fs::read(&journal_path).unwrap()).unwrap();
    assert_eq!(debt.state, JournalState::Committed);
    assert!(debt.deleted_files[0].starts_with(ASIDE_PREFIX));

    assert!(recover_in(app_dir).is_ok());
    assert!(!journal_path.exists());
    assert!(!app_dir.join(&debt.deleted_files[0]).exists());
}

/// An app started while the updater applies finds a pending journal. Rolled back then, the updater
/// renames over files put back, and the journal its own failure would need is gone.
#[cfg(target_os = "linux")]
#[test]
fn a_journal_its_updater_still_holds_is_left_to_it_and_a_dead_ones_is_rolled_back() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = root.path();
    let journal_path = app_dir.join(JOURNAL_FILE);
    let staging = app_dir.join(STAGING_DIR);
    fs::create_dir(&staging).unwrap();
    fs::write(app_dir.join("app.bin"), b"new").unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    let journal = pending(vec![jfile("app.bin", "app.bin.bak")]);
    fs::write(&journal_path, serde_json::to_vec(&journal).unwrap()).unwrap();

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
