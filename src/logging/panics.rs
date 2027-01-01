//! A line in `console.log` for a panic on any thread, kept in memory until the file may be opened.

use super::budget::{ERR_BURST, ErrBudget, PROCESS_START, budget_now_ms, err_budget};
use super::file::{open_console_log, sink_dir};
use super::line::compose_line;
use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU32, AtomicU64};
use std::sync::{LazyLock, Mutex, OnceLock};
use time::{OffsetDateTime, UtcOffset};

/// Panics kept before the session log exists, and how many more were turned away.
pub(super) struct PendingPanics {
    lines: Vec<String>,
    dropped: u32,
}

impl PendingPanics {
    fn keep(&mut self, line: String) {
        if self.lines.len() < PANIC_PENDING_MAX {
            self.lines.push(line);
        } else {
            self.dropped = self.dropped.saturating_add(1);
        }
    }

    fn is_empty(&self) -> bool {
        self.lines.is_empty() && self.dropped == 0
    }
}

const PANIC_PENDING_MAX: usize = 16;
const PANIC_TEXT_MAX: usize = 2048;

/// The panics' own budget, same rule and burst as `verr!`'s; `err_budget` reads and writes only
/// the pair it is given, keeping a flood of one kind from spending the other's.
static PANIC_STATE: AtomicU64 = AtomicU64::new(ERR_BURST as u64);
static PANIC_MISSED: AtomicU32 = AtomicU32::new(0);

/// `Some` until the sink first opens, `adopt_session_log` included: writing earlier would open
/// the file the rotation needs untouched. The hook takes this lock and nothing under it may
/// panic; nothing does (a push into reserved room, a counter, a `take`).
static PENDING_PANICS: Mutex<Option<PendingPanics>> = Mutex::new(Some(PendingPanics {
    lines: Vec::new(),
    dropped: 0,
}));

/// A second handle on `console.log`, written with no lock. The hook runs before the unwind frees
/// anything; a thread panicking inside `FILE_SINK`'s guard would wait on itself.
static PANIC_FILE: OnceLock<File> = OnceLock::new();

/// Called once the file is open for good: the sink never reopens it, and `try_clone` shares
/// its offset and append mode.
pub(super) fn keep_for_panics(file: &File) {
    if let Ok(clone) = file.try_clone() {
        let _ = PANIC_FILE.set(clone);
    }
}

pub(super) fn take_pending_panics() -> Option<PendingPanics> {
    PENDING_PANICS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

pub(super) fn flush_panics(file: &mut File, waiting: PendingPanics) {
    for line in &waiting.lines {
        let _ = file.write_all(line.as_bytes());
    }
    if waiting.dropped > 0 {
        let note = compose_line(
            hook_time(),
            format_args!(
                "[LOG]    {} panic lines were not kept before the log opened",
                waiting.dropped
            ),
        );
        let _ = file.write_all(note.as_bytes());
    }
}

/// Ends the wait once `adopt_session_log` has rotated; opens the sink only if a panic is owed.
pub(super) fn release_pending_panics(dir: Option<&Path>, sink: &mut Option<File>) {
    let Some(waiting) = take_pending_panics().filter(|waiting| !waiting.is_empty()) else {
        return;
    };
    if sink.is_none()
        && let Some(dir) = dir
    {
        *sink = open_console_log(dir);
    }
    if let Some(file) = sink.as_mut() {
        flush_panics(file, waiting);
        keep_for_panics(file);
    }
}

/// The clock as the hook can read it: no step panics, and the epoch stands in when the system
/// clock is out of the `time` crate's range.
fn hook_time() -> OffsetDateTime {
    let utc = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .ok()
        .and_then(|elapsed| i128::try_from(elapsed.as_nanos()).ok())
        .and_then(|nanos| OffsetDateTime::from_unix_timestamp_nanos(nanos).ok())
        .unwrap_or(OffsetDateTime::UNIX_EPOCH);
    UtcOffset::local_offset_at(utc)
        .ok()
        .and_then(|offset| utc.checked_to_offset(offset))
        .unwrap_or(utc)
}

/// Where a panic's line goes, from whatever thread panicked, holding whatever it held.
fn record_panic_line(line: String) {
    if let Some(mut file) = PANIC_FILE.get() {
        let _ = file.write_all(line.as_bytes());
        return;
    }
    {
        let mut pending = PENDING_PANICS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(waiting) = pending.as_mut() {
            waiting.keep(line);
            return;
        }
    }
    // Rotated, and nothing has opened the sink since: level 0 with no failure yet.
    if let Some(dir) = sink_dir()
        && let Some(file) = open_console_log(dir)
    {
        let mut handle = &file;
        let _ = handle.write_all(line.as_bytes());
        let _ = PANIC_FILE.set(file);
    }
}

/// The line `console.log` gets for a panic, under the panics' own budget. Nothing in here may
/// panic: a panic inside the hook aborts the process, `catch_unwind` or not.
fn log_panic(info: &std::panic::PanicHookInfo<'_>) {
    let missed = match err_budget(budget_now_ms(), &PANIC_STATE, &PANIC_MISSED) {
        ErrBudget::Drop => return,
        ErrBudget::Write => 0,
        ErrBudget::WroteAfterMissing(missed) => missed,
    };
    let now = hook_time();
    if missed > 0 {
        record_panic_line(compose_line(
            now,
            format_args!(
                "[LOG]    {missed} panic lines went unwritten while their budget was spent"
            ),
        ));
    }
    // Cut first, bounding what the hook allocates. The scrub of a prefix keeps every cut it would
    // make on the whole: no query outlives it.
    let message = crate::util::truncate_str(
        crate::platform::refusal::panic_message(info.payload()),
        PANIC_TEXT_MAX,
    );
    let message = crate::util::redact_urls_in(message);
    let (file, line) = info
        .location()
        .map_or(("an unknown location", 0), |at| (at.file(), at.line()));
    // Panics only once the thread's data is destroyed, from a TLS destructor, which aborts anyway.
    let thread = std::thread::current();
    record_panic_line(compose_line(
        now,
        format_args!(
            "[PANIC]  thread '{}' panicked at {file}:{line}: {message}",
            thread.name().unwrap_or("<unnamed>")
        ),
    ));
}

/// Makes every panic of the process, on any thread, a line of `console.log` before the previous
/// hook runs.
pub(crate) fn install_panic_log() {
    LazyLock::force(&PROCESS_START);
    if let Some(waiting) = PENDING_PANICS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .as_mut()
    {
        waiting.lines.reserve_exact(PANIC_PENDING_MAX);
    }
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        log_panic(info);
        previous(info);
    }));
}

#[cfg(test)]
#[path = "../../tests/unit/logging/panics.rs"]
pub(super) mod tests;
