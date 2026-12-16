//! Tests for `updater-contract/src/journal.rs`, attached to it by `#[path]`.

use std::fs;
use std::io;
use std::path::Path;

use super::{
    Aside, Found, Journal, JournalFile, JournalState, Landed, Resolution, flush_dir_with, read,
    sweep_asides, write_with,
};
use crate::names::{ASIDE_PREFIX, JOURNAL_FILE, MANIFEST_FILE};

fn journal(state: JournalState, files: Vec<JournalFile>, deleted: &[&str]) -> Journal {
    Journal {
        version: "9.9.9-test".into(),
        state,
        files,
        deleted_files: deleted.iter().map(|p| (*p).into()).collect(),
        carried: Vec::new(),
    }
}

fn jfile(path: &str, backup: &str, is_new: bool) -> JournalFile {
    JournalFile {
        path: path.into(),
        backup: backup.into(),
        is_new,
    }
}

fn app_dir(root: &Path) -> std::path::PathBuf {
    let app_dir = root.join("app");
    fs::create_dir(&app_dir).unwrap();
    app_dir
}

/// The journal is unsigned on-disk state: a path or backup climbing out of the app dir must
/// neither delete nor rename the file it reaches, in rollback and in cleanup. One row per guard.
#[test]
fn a_journal_entry_that_leaves_the_app_dir_touches_nothing_outside_it() {
    for (guard, state, entry) in [
        (
            "the rollback delete of a new file",
            JournalState::Pending,
            jfile("../outside.txt", "", true),
        ),
        (
            "the rollback rename of a backup",
            JournalState::Pending,
            jfile("app.bin", "../outside.txt", false),
        ),
        (
            "the cleanup delete of a backup",
            JournalState::Committed,
            jfile("app.bin", "../outside.txt", false),
        ),
    ] {
        let root = tempfile::tempdir().unwrap();
        let app_dir = app_dir(root.path());
        let outside = root.path().join("outside.txt");
        fs::write(&outside, b"keep me").unwrap();

        let _ = journal(state, vec![entry], &[]).resolve(&app_dir);

        assert!(outside.exists(), "{guard} reached a file outside app_dir");
        assert!(
            !app_dir.join("app.bin").exists(),
            "{guard} pulled a file into app_dir"
        );
    }
}

#[test]
fn a_rollback_puts_back_each_backup_and_removes_each_new_file() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    fs::write(app_dir.join("app.bin"), b"new-broken").unwrap();
    fs::write(app_dir.join("app.bin.bak"), b"old-good").unwrap();
    fs::write(app_dir.join("added.bin"), b"brand-new").unwrap();
    let pending = journal(
        JournalState::Pending,
        vec![
            jfile("app.bin", "app.bin.bak", false),
            jfile("added.bin", "added.bin.bak", true),
        ],
        &[],
    );

    assert!(matches!(pending.resolve(&app_dir), Resolution::Done));
    assert_eq!(fs::read(app_dir.join("app.bin")).unwrap(), b"old-good");
    assert!(!app_dir.join("app.bin.bak").exists());
    assert!(!app_dir.join("added.bin").exists());
}

/// A file that cannot be put back keeps the install mixed: reported, never read as done, and the
/// entries after it still restored.
#[test]
fn a_rollback_that_cannot_restore_a_file_says_so_and_restores_the_rest() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    // A rename of a file onto a non-empty folder fails on every OS.
    fs::create_dir_all(app_dir.join("stuck/inside")).unwrap();
    fs::write(app_dir.join("stuck.bak"), b"old").unwrap();
    fs::write(app_dir.join("later.bin"), b"new").unwrap();
    fs::write(app_dir.join("later.bin.bak"), b"old-later").unwrap();
    let pending = journal(
        JournalState::Pending,
        vec![
            jfile("stuck", "stuck.bak", false),
            jfile("later.bin", "later.bin.bak", false),
        ],
        &[],
    );

    match pending.resolve(&app_dir) {
        Resolution::Inconsistent(failed) => {
            assert_eq!(failed.len(), 1);
            assert_eq!(failed[0].path, "stuck");
        }
        _ => panic!("a file left unrestored reads as resolved"),
    }
    assert_eq!(fs::read(app_dir.join("later.bin")).unwrap(), b"old-later");
}

/// A committed apply's leftovers that cannot go are reported until they can, then it finishes.
#[test]
fn a_committed_journal_is_done_only_once_its_leftovers_are_gone() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    fs::create_dir_all(app_dir.join("obsolete/inside")).unwrap();
    let committed = journal(
        JournalState::Committed,
        vec![jfile("app.bin", "app.bin.bak", false)],
        &["obsolete"],
    );

    assert!(matches!(
        committed.resolve(&app_dir),
        Resolution::Leftovers(failed) if failed.len() == 1 && failed[0].path == "obsolete"
    ));
    assert!(!app_dir.join("app.bin.bak").exists());

    fs::remove_dir_all(app_dir.join("obsolete")).unwrap();
    assert!(matches!(committed.resolve(&app_dir), Resolution::Done));
}

/// Another version unpacked over the folder can ship a file this journal still owes. Deleting it
/// breaks that install, with nothing said.
#[test]
fn a_committed_journal_spares_what_the_installed_version_ships() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    fs::write(app_dir.join("app.bin.bak"), b"old").unwrap();
    fs::write(app_dir.join("lib.dll"), b"live again").unwrap();
    let installed = serde_json::json!({
        "version": "1.0.0",
        "min_version": "0.0.0",
        "target": "any",
        "files": { "lib.dll": { "sha256": "", "size": 0 } },
    });
    fs::write(app_dir.join(MANIFEST_FILE), installed.to_string()).unwrap();
    let committed = journal(
        JournalState::Committed,
        vec![jfile("app.bin", "app.bin.bak", false)],
        &["lib.dll"],
    );

    assert!(matches!(committed.resolve(&app_dir), Resolution::Done));
    assert!(app_dir.join("lib.dll").exists(), "a live file was deleted");
    assert!(!app_dir.join("app.bin.bak").exists());
}

/// Nothing says which files are live while the installed manifest is damaged: they stay owed.
#[test]
fn a_committed_journal_deletes_nothing_on_an_unusable_manifest() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    fs::write(app_dir.join("lib.dll"), b"perhaps live").unwrap();
    fs::write(app_dir.join(MANIFEST_FILE), b"{").unwrap();
    let committed = journal(JournalState::Committed, Vec::new(), &["lib.dll"]);

    assert!(matches!(
        committed.resolve(&app_dir),
        Resolution::Leftovers(owed) if owed.len() == 1 && owed[0].path == "lib.dll"
    ));
    assert!(app_dir.join("lib.dll").exists());
}

/// What the helper of an earlier release wrote, field for field, and a state from a later one.
#[test]
fn a_journal_from_another_release_reads() {
    let root = tempfile::tempdir().unwrap();
    for (text, state) in [
        (
            r#"{"version":"0.0.22-alpha","state":"pending","files":[{"path":"a","backup":"a.bak"}]}"#,
            JournalState::Pending,
        ),
        (
            r#"{"version":"9.0.0","state":"rolling_back","files":[],"deleted_files":[],"extra":1}"#,
            JournalState::Unknown,
        ),
    ] {
        fs::write(root.path().join(JOURNAL_FILE), text).unwrap();
        match read(root.path()) {
            Found::Journal(j) => assert_eq!(j.state, state, "{text}"),
            _ => panic!("{text} did not read"),
        }
    }
    let unknown = journal(JournalState::Unknown, Vec::new(), &[]);
    assert!(matches!(unknown.resolve(root.path()), Resolution::Unknown));
}

/// An undone pending journal owes its carried debt and its asides; a committed one is never
/// undone, and committing a pending journal drops the carried debt from what is written.
#[test]
fn an_undone_pending_journal_owes_what_it_carried_and_set_aside() {
    let mut pending = journal(JournalState::Pending, Vec::new(), &["new-obsolete"]);
    pending.carried = vec!["old-leftover".into()];
    let asides = [Aside {
        path: "bin/lib.dll".into(),
        name: format!("{ASIDE_PREFIX}1.0"),
    }];

    let debt = pending.debt_after_undo(&asides).unwrap();
    assert_eq!(debt.state, JournalState::Committed);
    assert_eq!(
        debt.deleted_files,
        [format!("{ASIDE_PREFIX}1.0"), "old-leftover".into()]
    );
    assert!(
        journal(JournalState::Pending, Vec::new(), &[])
            .debt_after_undo(&[])
            .is_none()
    );

    let committed = pending.commit();
    assert!(committed.debt_after_undo(&asides).is_none());
    let text = serde_json::to_string(&committed).unwrap();
    assert!(!text.contains("carried"), "{text}");
}

/// A file a process maps refuses the rollback's rename; moved aside, the backup takes its name and
/// the install is whole. A ReadOnly target refuses the same way (std 1.100).
#[cfg(windows)]
#[test]
fn a_rollback_onto_a_file_that_refuses_replacement_sets_it_aside() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    fs::create_dir(app_dir.join("bin")).unwrap();
    let original = app_dir.join("bin/lib.dll");
    fs::write(&original, b"new-held").unwrap();
    fs::write(app_dir.join("bin/lib.dll.bak"), b"old-good").unwrap();
    let mut perms = fs::metadata(&original).unwrap().permissions();
    perms.set_readonly(true);
    fs::set_permissions(&original, perms).unwrap();
    let pending = journal(
        JournalState::Pending,
        vec![jfile("bin/lib.dll", "bin/lib.dll.bak", false)],
        &[],
    );

    let Resolution::PutBack(asides) = pending.resolve(&app_dir) else {
        panic!("a refused rollback rename did not set the file aside");
    };
    assert_eq!(asides.len(), 1);
    assert_eq!(asides[0].path, "bin/lib.dll");
    assert!(asides[0].name.starts_with(ASIDE_PREFIX));
    assert_eq!(fs::read(&original).unwrap(), b"old-good");
    assert_eq!(
        fs::read(app_dir.join(&asides[0].name)).unwrap(),
        b"new-held"
    );
}

/// The sweep deletes the files named with the reserved prefix at the top of the install folder,
/// and nothing that only resembles them.
#[test]
fn the_aside_sweep_deletes_only_top_level_aside_files() {
    let root = tempfile::tempdir().unwrap();
    let app_dir = app_dir(root.path());
    let aside = app_dir.join(format!("{ASIDE_PREFIX}123.0"));
    fs::write(&aside, b"image").unwrap();
    let kept = [
        "app.exe.old-123".to_owned(),
        "notes.txt".to_owned(),
        format!("bin/{ASIDE_PREFIX}9.9"),
        format!("{ASIDE_PREFIX}dir/inside"),
    ];
    for path in &kept {
        let path = app_dir.join(path);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, b"keep").unwrap();
    }

    assert!(sweep_asides(&app_dir).is_empty());
    assert!(!aside.exists());
    for path in &kept {
        assert!(app_dir.join(path).exists(), "{path} was swept");
    }
}

/// Past the rename the new journal is what readers see: a failed flush is reported as durability
/// lost, never as the write failing. Only a flush the filesystem offers and refuses counts.
#[test]
fn a_failed_folder_flush_still_leaves_the_new_journal_in_place() {
    let root = tempfile::tempdir().unwrap();
    let committed = journal(JournalState::Committed, Vec::new(), &["gone"]);
    for (error, failed) in [
        (io::ErrorKind::InvalidInput, false),
        (io::ErrorKind::Unsupported, false),
        (io::ErrorKind::Other, true),
    ] {
        let pending = journal(JournalState::Pending, Vec::new(), &[]);
        fs::write(
            root.path().join(JOURNAL_FILE),
            serde_json::to_vec(&pending).unwrap(),
        )
        .unwrap();
        let landed = write_with(root.path(), &committed, |_| Err(error.into())).unwrap();
        assert!(matches!(landed, Landed::NameNotFlushed(_)), "{error:?}");
        assert_eq!(landed.flush_failed().is_some(), failed, "{error:?}");
        assert!(matches!(
            read(root.path()),
            Found::Journal(j) if j.state == JournalState::Committed
        ));
    }
}

/// A folder this process cannot open is tolerated; a flush that is refused is not.
#[test]
fn only_a_folder_that_cannot_be_opened_counts_as_no_flush() {
    let denied = || -> io::Result<()> { Err(io::ErrorKind::PermissionDenied.into()) };
    let unopened = flush_dir_with(denied, |()| Ok(())).unwrap_err();
    assert_eq!(unopened.kind(), io::ErrorKind::Unsupported);
    assert!(Landed::NameNotFlushed(unopened).flush_failed().is_none());

    let refused = flush_dir_with(|| Ok(()), |()| denied()).unwrap_err();
    assert!(Landed::NameNotFlushed(refused).flush_failed().is_some());
}

/// A torn journal names nothing and may go; one that cannot be read may name files to restore.
#[test]
fn a_torn_journal_is_told_apart_from_an_unreadable_one() {
    let root = tempfile::tempdir().unwrap();
    fs::write(root.path().join(JOURNAL_FILE), b"").unwrap();
    assert!(matches!(read(root.path()), Found::Torn));

    let other = tempfile::tempdir().unwrap();
    fs::create_dir(other.path().join(JOURNAL_FILE)).unwrap();
    assert!(matches!(read(other.path()), Found::Unreadable(_)));
}
