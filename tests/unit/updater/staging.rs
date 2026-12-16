//! Tests for `src/updater/staging.rs`, attached to it by `#[path]`.

use super::*;

fn manifest() -> String {
    manifest_asset_name()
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

/// A staging of `version`, as a finished download leaves it.
fn stage_naming(app_dir: &Path, version: &str) {
    stage(app_dir);
    let named = serde_json::json!({
        "version": version,
        "min_version": "0.0.0",
        "target": updater_contract::TARGET,
        "files": {},
    });
    fs::write(
        app_dir.join(STAGING_DIR).join(manifest()),
        named.to_string(),
    )
    .unwrap();
}

fn survives_a_sweep(app_dir: &Path) -> bool {
    sweep_trash_in(app_dir);
    app_dir.join(STAGING_DIR).join("bin/libcef.so").exists()
}

/// An apply that was killed, or could not delete its staging, can leave one without a manifest,
/// or one no newer than this build, which an older exe put back would offer at every launch. A
/// newer one is a finished download.
#[test]
fn the_sweep_deletes_a_staging_that_is_no_update_and_keeps_a_newer_one() {
    let newer = tempfile::tempdir().unwrap();
    stage_naming(newer.path(), "999.0.0");
    assert!(
        survives_a_sweep(newer.path()),
        "a newer staging was deleted"
    );

    let own = tempfile::tempdir().unwrap();
    stage_naming(own.path(), env!("CARGO_PKG_VERSION"));
    assert!(
        !survives_a_sweep(own.path()),
        "this build's own staging stayed"
    );

    let spent = tempfile::tempdir().unwrap();
    stage(spent.path());
    fs::remove_file(spent.path().join(STAGING_DIR).join(manifest())).unwrap();
    assert!(
        !survives_a_sweep(spent.path()),
        "a staging without its manifest stayed"
    );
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
