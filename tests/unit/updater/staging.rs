//! Tests for `src/updater/staging.rs`, attached to it by `#[path]`.

use super::*;

fn manifest() -> String {
    super::super::manifest_name()
}

/// A live-attempt counter private to each test; the process-wide one is shared by parallel tests.
fn live() -> &'static AtomicUsize {
    Box::leak(Box::new(AtomicUsize::new(0)))
}

/// A staging as a finished download leaves it: files, then the manifest written last.
fn stage(app_dir: &Path) {
    let staging = app_dir.join(STAGING_DIR);
    fs::create_dir_all(staging.join("bin")).unwrap();
    fs::write(staging.join("bin/libcef.so"), b"x").unwrap();
    fs::write(staging.join(manifest()), b"{}").unwrap();
}

/// A plugin can chain cancels and downloads, and each cancelled extraction keeps its tree until it
/// ends.
#[test]
fn attempts_past_the_cap_are_refused_until_one_is_deleted() {
    let dir = tempfile::tempdir().unwrap();
    let live = live();
    let name = |n: u32| format!("{ATTEMPT_PREFIX}{n}");
    let first = Attempt::create_in(dir.path(), &name(1), live).unwrap();
    let _second = Attempt::create_in(dir.path(), &name(2), live).unwrap();

    assert!(Attempt::create_in(dir.path(), &name(3), live).is_err());
    drop(first);
    Attempt::create_in(dir.path(), &name(3), live).unwrap();
}

/// A download that ends during a pause drops its promotion unfinished; by then the staging's
/// name may belong to a new download.
#[test]
fn a_promotion_dropped_unfinished_deletes_only_its_trash() {
    let dir = tempfile::tempdir().unwrap();
    stage(dir.path());
    let attempt = Attempt::create_in(dir.path(), &format!("{ATTEMPT_PREFIX}t"), live()).unwrap();
    // With the attempt folder gone, every try fails at its final rename, after setting aside
    // whatever holds the staging's name.
    fs::remove_dir(attempt.path()).unwrap();
    let mut promotion = Promotion::default();
    let trash = trash_name();
    assert!(promotion.try_once_in(&attempt, &trash).is_err());
    stage(dir.path());
    let blocked = ".update-staging.trash-taken";
    // A non-empty directory under the trash name: no rename replaces it.
    fs::create_dir_all(dir.path().join(blocked).join("x")).unwrap();
    assert!(promotion.try_once_in(&attempt, blocked).is_err());

    drop(promotion);

    assert!(!dir.path().join(&trash).exists(), "the trash was left");
    assert!(
        dir.path().join(STAGING_DIR).join("bin/libcef.so").exists(),
        "the staging was deleted by name"
    );
}
