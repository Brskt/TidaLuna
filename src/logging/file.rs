//! `console.log` on disk: opening it, and archiving the one an earlier session left.

use std::fs::File;
use std::path::Path;
use time::{OffsetDateTime, UtcOffset};

pub(super) fn open_console_log(dir: &Path) -> Option<File> {
    // Create the data dir first: on a fresh profile this runs before main's own
    // create_dir_all, and OpenOptions won't create missing parents.
    let _ = std::fs::create_dir_all(dir);
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("console.log"))
        .ok()
}

#[cfg(not(test))]
pub(super) fn sink_dir() -> Option<&'static Path> {
    crate::state::data_dir()
}

/// No file under test: a `verr!` a test provokes is read through `take_lines`, which a
/// `console.log` shared by every test of the process would only duplicate. The panic hook's tests
/// run in a child process of their own, whose parent names the directory to read back.
#[cfg(test)]
pub(super) fn sink_dir() -> Option<&'static Path> {
    static CHILD: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    CHILD
        .get_or_init(|| std::env::var_os(super::panics::tests::CHILD_DIR).map(Into::into))
        .as_deref()
}

/// Rotates unless this process already holds a handle on the file: an empty slot proves it holds
/// none. The slot stays held across the rename, and a `verr!` on another thread cannot open the
/// file midway.
pub(super) fn adopt_leftover(dir: &Path, sink: &mut Option<File>) {
    if sink.is_some() {
        return;
    }
    rotate_console_log(dir);
}

/// Archive filename for a rotated session log, e.g.
/// `console-2026-06-07_14-30-05-000.log`. Millisecond precision keeps two
/// same-second rotations from colliding (the `rename` would overwrite) while the
/// fixed-width fields keep lexicographic order == chronological for `prune_logs`.
fn archive_name(ts: OffsetDateTime) -> String {
    format!(
        "console-{:04}-{:02}-{:02}_{:02}-{:02}-{:02}-{:03}.log",
        ts.year(),
        u8::from(ts.month()),
        ts.day(),
        ts.hour(),
        ts.minute(),
        ts.second(),
        ts.millisecond(),
    )
}

/// Keep only the `keep` newest `console-*.log` archives in `dir`; delete the rest.
/// Names embed a `YYYY-MM-DD_HH-MM-SS` stamp; lexicographic order == chronological.
fn prune_logs(dir: &Path, keep: usize) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut files: Vec<std::path::PathBuf> = entries
        .flatten()
        .map(|e| e.path())
        .filter(|p| {
            p.file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.starts_with("console-") && n.ends_with(".log"))
        })
        .collect();
    files.sort();
    if files.len() > keep {
        for old in &files[..files.len() - keep] {
            let _ = std::fs::remove_file(old);
        }
    }
}

/// Best-effort local offset; falls back to UTC (mirrors `print_log`'s guard,
/// since `current_local_offset` can fail off the main thread).
fn local_offset() -> UtcOffset {
    UtcOffset::current_local_offset().unwrap_or(UtcOffset::UTC)
}

/// Archive a leftover `console.log` into `<data_dir>/logs/` named by its
/// last-modified time, then prune to the 20 most recent. `console.log` always
/// means "this session"; `logs/` holds past sessions.
///
/// Reached only through `adopt_session_log`, which owns both preconditions: that the launch is
/// past the guard (the lock held or not), and that nothing here holds the file yet. Unconditional
/// from there, archiving a leftover even when this session keeps logging off.
fn rotate_console_log(data_dir: &Path) {
    let current = data_dir.join("console.log");
    let Ok(meta) = std::fs::metadata(&current) else {
        return; // nothing to rotate
    };
    let ts = meta
        .modified()
        .ok()
        .map(|m| OffsetDateTime::from(m).to_offset(local_offset()))
        .unwrap_or_else(|| {
            OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
        });

    let logs_dir = data_dir.join("logs");
    if std::fs::create_dir_all(&logs_dir).is_err() {
        return;
    }
    let _ = std::fs::rename(&current, logs_dir.join(archive_name(ts)));
    prune_logs(&logs_dir, 20);
}

#[cfg(test)]
#[path = "../../tests/unit/logging/file.rs"]
mod tests;
