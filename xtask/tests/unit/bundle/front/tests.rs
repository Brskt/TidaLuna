//! Tests for `xtask/src/bundle/front.rs`, attached to it by `#[path]`.

use super::copy_front;
use crate::front_files::TOP_FILES;

/// A fresh directory under the system temp dir; xtask carries no `tempfile`.
fn scratch(tag: &str) -> std::path::PathBuf {
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let dir = std::env::temp_dir().join(format!("xtask-{tag}-{}-{nanos}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

/// A script added to `frontend/early-runtime/` reaches the bundle without a second list to update
/// (the app refuses to start when a script is missing).
#[test]
fn copy_front_takes_every_early_runtime_script_the_build_produced() {
    let src = scratch("front-src");
    for top in TOP_FILES {
        std::fs::write(src.join(top), "x").unwrap();
    }
    std::fs::create_dir(src.join("early-runtime")).unwrap();
    for script in ["a_known.js", "a_new_one.js"] {
        std::fs::write(src.join("early-runtime").join(script), "x").unwrap();
    }
    std::fs::write(src.join("quickjs-dom.js"), "stale").unwrap();
    let out = scratch("front-dst");
    let dst = out.join("frontend");

    let copied = copy_front(&src, &dst);
    let new_one = dst.join("early-runtime/a_new_one.js").is_file();
    let known = dst.join("early-runtime/a_known.js").is_file();
    let bundle = dst.join("bundle.js").is_file();
    let stale = dst.join("quickjs-dom.js").exists();
    let _ = std::fs::remove_dir_all(&src);
    let _ = std::fs::remove_dir_all(&out);

    copied.expect("copies");
    assert!(new_one && known && bundle);
    assert!(!stale, "only the allowlist ships");
}

/// A `node_modules` restored from a cache misses a dependency patch the lock added since: without
/// an install over it, the front builds without the patch and nothing fails.
#[cfg(unix)]
#[test]
fn build_front_installs_over_an_existing_node_modules_before_building() {
    let root = scratch("front-build");
    std::fs::create_dir_all(root.join("frontend/node_modules")).unwrap();
    let bun =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/unit/bundle/front/fake-bun");

    let built = super::build_front_with(&bun, &root);
    let calls = std::fs::read_to_string(root.join("frontend/calls.log"));
    let _ = std::fs::remove_dir_all(&root);

    built.expect("builds");
    assert_eq!(
        calls.expect("bun ran in frontend/"),
        "install --frozen-lockfile\nesbuild.config.ts\n"
    );
}
