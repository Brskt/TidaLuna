//! Tests for `src/plugins/transpiled.rs`, attached to it by `#[path]`.

use super::*;

const NAME: &str = "https://x/p.mts";

fn cache() -> (TranspileCache, tempfile::TempDir) {
    let dir = tempfile::tempdir().unwrap();
    (TranspileCache::new(dir.path().join("plugin_js")), dir)
}

fn file_of(cache: &TranspileCache, name: &str) -> PathBuf {
    cache.dir.join(file_name(name))
}

/// A kept transpile runs in place of the helper's output. Served for another source, it would run
/// code the plugin never shipped.
#[test]
fn a_kept_transpile_serves_only_its_own_source() {
    let (cache, _dir) = cache();
    cache.put(NAME, "source v1", "js of v1").unwrap();

    assert_eq!(cache.get(NAME, "source v1").as_deref(), Some("js of v1"));
    assert_eq!(
        cache.get(NAME, "source v2"),
        None,
        "served for another source"
    );
}

/// A new version takes its url's file from the last one: a plugin that calls for updates of its
/// own source over and over keeps one file, which serves only the source its header names.
#[test]
fn a_url_keeps_one_file_whatever_its_versions() {
    let (cache, _dir) = cache();
    cache.put(NAME, "source v0", "js of v0").unwrap();
    cache.put(NAME, "source v1", "js of v1").unwrap();

    assert_eq!(std::fs::read_dir(&cache.dir).unwrap().count(), 1);
    assert_eq!(cache.get(NAME, "source v1").as_deref(), Some("js of v1"));
}

/// A file a power cut tore is a miss, never code.
#[test]
fn a_file_not_read_back_whole_is_a_miss() {
    let (cache, _dir) = cache();
    cache.put(NAME, "source v1", "js of v1").unwrap();
    assert_eq!(cache.get(NAME, "source v1").as_deref(), Some("js of v1"));

    let path = file_of(&cache, NAME);
    let mut bytes = std::fs::read(&path).unwrap();
    bytes.pop();
    std::fs::write(&path, bytes).unwrap();
    assert_eq!(cache.get(NAME, "source v1"), None);
}

/// A directory can sit at a file's name, whoever put it there. The put fails at once: on Windows
/// the rename would retry it for its whole budget, at every load of that plugin.
#[test]
fn a_put_over_a_planted_directory_fails_at_once() {
    let (cache, _dir) = cache();
    std::fs::create_dir_all(file_of(&cache, NAME)).unwrap();

    let refused = cache.put(NAME, "source v1", "js of v1").unwrap_err();
    assert_eq!(refused.kind(), std::io::ErrorKind::AlreadyExists);
    assert_eq!(cache.get(NAME, "source v1"), None);
}
