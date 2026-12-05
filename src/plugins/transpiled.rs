//! The plugins' transpiled code, kept on disk: a later load of the same source skips the helper,
//! a process per plugin. Out of plugins.db, where a damaged row blocks every delete that cascades
//! onto it; here a damaged file costs one transpile.

use std::collections::HashSet;
use std::io::Write;
use std::path::PathBuf;
use std::time::SystemTime;

use sha2::{Digest, Sha256};

use super::store::content_hash;
use super::transpile::transform_key;

/// The tag a file opens with, bumped with its layout.
const FORMAT: &str = "luna-js 2";

/// SHA-256 in lowercase hex. A plugin picks its own source; what vouches for one must resist a
/// second preimage: under the xxHash of `content_hash`, a plugin could have its code run as another's.
fn digest(bytes: &[u8]) -> String {
    base16ct::lower::encode_string(&Sha256::digest(bytes))
}

pub(crate) struct TranspileCache {
    dir: PathBuf,
}

pub(crate) static TRANSPILE_CACHE: std::sync::LazyLock<TranspileCache> =
    std::sync::LazyLock::new(|| {
        TranspileCache::new(
            crate::state::cache_data_dir()
                .join("cache")
                .join("plugin_js"),
        )
    });

/// The name the helper is given for a plugin's source.
pub(crate) fn source_name(url: &str) -> String {
    format!("{url}.mts")
}

/// What a file's transpile depends on beyond its name, which names the file: the transform and the
/// source.
struct Key {
    transform: &'static str,
    source_hash: String,
}

impl Key {
    fn of(code: &str) -> Self {
        Self {
            transform: transform_key(),
            source_hash: digest(code.as_bytes()),
        }
    }

    /// The first line, which names what the rest must be. The js is summed only to catch a torn
    /// file: whoever can write one here can write the sum too.
    fn header(&self, js: &str) -> String {
        format!(
            "{FORMAT} {} {} {}\n",
            self.transform,
            self.source_hash,
            content_hash(js)
        )
    }
}

/// The file of the source the helper knows as `name`: one per plugin url, and a new version takes
/// the last one's place instead of piling up beside it. Its header says which source it holds.
fn file_name(name: &str) -> String {
    format!("{}.js", digest(name.as_bytes()))
}

/// One file of the cache directory, as the sweep sees it.
struct CacheEntry {
    path: PathBuf,
    modified: SystemTime,
}

/// The files no stored url names. One younger than `STALE_AFTER` stays (a put's temporary file,
/// still being written), and so does one dated ahead of `now`.
fn plan_sweep(entries: Vec<CacheEntry>, live: &HashSet<String>, now: SystemTime) -> Vec<PathBuf> {
    entries
        .into_iter()
        .filter(|entry| {
            let named = entry
                .path
                .file_name()
                .and_then(|name| name.to_str())
                .is_some_and(|name| live.contains(name));
            !named
                && now
                    .duration_since(entry.modified)
                    .is_ok_and(|age| age >= crate::video::cover_cache::STALE_AFTER)
        })
        .map(|entry| entry.path)
        .collect()
}

impl TranspileCache {
    pub(crate) fn new(dir: PathBuf) -> Self {
        Self { dir }
    }

    /// The kept transpile of `code` under `name`, or `None`: none kept, one of another source, or
    /// a file not read back whole, which its first line catches.
    pub(crate) fn get(&self, name: &str, code: &str) -> Option<String> {
        let key = Key::of(code);
        let bytes = match std::fs::read(self.dir.join(file_name(name))) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
            Err(e) => {
                crate::vprintln!("[PLUGIN] Kept transpile unreadable, transpiling again: {e}");
                return None;
            }
        };
        let text = String::from_utf8(bytes).ok()?;
        let (_, js) = text.split_once('\n')?;
        text.starts_with(&key.header(js)).then(|| js.to_string())
    }

    /// Keep `js`, transpiled from `code` under `name`. Written whole under a temporary name, then
    /// renamed into place; no sync, as a file a power cut tore fails its first line.
    pub(crate) fn put(&self, name: &str, code: &str, js: &str) -> std::io::Result<()> {
        let key = Key::of(code);
        let path = self.dir.join(file_name(name));
        // A directory planted at the name would hold the rename's retries for their whole budget.
        if std::fs::symlink_metadata(&path).is_ok_and(|meta| !meta.is_file()) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "the name is taken by something that is not a file",
            ));
        }
        std::fs::create_dir_all(&self.dir)?;
        let mut staged = tempfile::NamedTempFile::new_in(&self.dir)?;
        staged.write_all(key.header(js).as_bytes())?;
        staged.write_all(js.as_bytes())?;
        crate::video::codec::persist_outlasting_holds(staged, &path)
    }

    /// Delete the files `live` does not name: an uninstalled plugin's, a moved one's old url's.
    /// Files only, never a directory or a link.
    fn sweep(&self, live: &HashSet<String>) {
        let Ok(listing) = std::fs::read_dir(&self.dir) else {
            return;
        };
        let entries = listing
            .flatten()
            .filter_map(|entry| {
                let meta = entry.metadata().ok().filter(|meta| meta.is_file())?;
                Some(CacheEntry {
                    path: entry.path(),
                    modified: meta.modified().ok()?,
                })
            })
            .collect();
        for path in plan_sweep(entries, live, SystemTime::now()) {
            if let Err(e) = std::fs::remove_file(&path) {
                crate::vprintln!("[PLUGIN] Deleting a kept transpile failed: {e}");
            }
        }
    }
}

/// The file the plugin stored at `url` is kept in, named as `put` names it.
fn live_name(url: &str) -> String {
    file_name(&source_name(url))
}

/// Once per process, at its first load pass; an uninstalled plugin's file waits for the next
/// launch. A list of urls that cannot be read sweeps nothing.
pub(crate) fn sweep_once() {
    static SWEPT: std::sync::Once = std::sync::Once::new();
    SWEPT.call_once(
        || match crate::state::db().call_plugins(|pc| super::store::stored_urls(pc)) {
            Ok(urls) => TRANSPILE_CACHE.sweep(&urls.iter().map(|url| live_name(url)).collect()),
            Err(e) => crate::vprintln!("[PLUGIN] Kept transpiles not swept: {e}"),
        },
    );
}

#[cfg(test)]
#[path = "../../tests/unit/plugins/transpiled.rs"]
mod tests;
