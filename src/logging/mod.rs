mod budget;
mod file;
mod line;
mod panics;

pub(crate) use line::{LINE_MAX, is_invisible_or_bidi};
pub(crate) use panics::install_panic_log;

use budget::{ERR_BURST, ErrBudget, budget_now_ms, err_budget};
use file::{adopt_leftover, open_console_log, sink_dir};
use line::compose_line;
use panics::{flush_panics, keep_for_panics, release_pending_panics, take_pending_panics};
use std::fs::File;
use std::io::Write;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex};
use time::OffsetDateTime;

/// Maximum supported log level; values are clamped to `0..=MAX_LOG_LEVEL`.
pub(crate) const MAX_LOG_LEVEL: u8 = 3;

/// The `LOGS` env var, parsed once. Acts as a dev floor for the effective level.
static ENV_LOG_LEVEL: LazyLock<u8> = LazyLock::new(|| {
    std::env::var("LOGS")
        .ok()
        .and_then(|v| v.parse::<u8>().ok())
        .filter(|&level| level <= MAX_LOG_LEVEL)
        .unwrap_or(0)
});

/// The live, runtime-mutable effective level. Initialised from the env floor at
/// the very top of `main`, then raised to `max(env, persisted)` once the DB is up.
static LOG_LEVEL: AtomicU8 = AtomicU8::new(0);

/// The `console.log` append handle. Opened lazily: when the level first reaches >= 1, or on the
/// first `verr!`, which writes whatever the level says and opens the sink at level 0 too.
static FILE_SINK: Mutex<Option<File>> = Mutex::new(None);

#[inline]
pub fn log_level() -> u8 {
    LOG_LEVEL.load(Ordering::Relaxed)
}

/// The `LOGS` env floor (read-once). Used by the Windows console sequencing in
/// `main`; the console *window* is Windows-only, as is this accessor.
#[cfg(target_os = "windows")]
pub(crate) fn env_log_level() -> u8 {
    *ENV_LOG_LEVEL
}

fn store_level(level: u8) {
    LOG_LEVEL.store(level, Ordering::Relaxed);
}

/// Seed the live level from the env floor before anything logs (top of `main`).
pub(crate) fn init_env_floor() {
    store_level(*ENV_LOG_LEVEL);
}

/// Apply a requested level live: clamp, raise to `max(env, requested)`, store, and
/// open the file sink if logging is now active. Used both at boot (with the
/// persisted value) and from the `settings.set_log_level` IPC handler.
pub(crate) fn set_log_level(requested: u8) {
    let level = effective_level(*ENV_LOG_LEVEL, requested.min(MAX_LOG_LEVEL));
    store_level(level);
    if level >= 1 {
        ensure_file_sink();
    }
}

/// Open `<data_dir>/console.log` for append if not already open. Idempotent.
fn ensure_file_sink() {
    let mut guard = FILE_SINK.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return;
    }
    // No data directory, no file: the line still reaches stderr, as `main`'s
    // refusal does.
    let Some(dir) = sink_dir() else {
        return;
    };
    if let Some(mut file) = open_console_log(dir) {
        // Once anyone opens the file the rotation is off the table: held panics are written now.
        if let Some(waiting) = take_pending_panics() {
            flush_panics(&mut file, waiting);
        }
        keep_for_panics(&file);
        *guard = Some(file);
    }
}

#[cfg(test)]
thread_local! {
    static TEST_LINES: std::cell::RefCell<Vec<String>> = const { std::cell::RefCell::new(Vec::new()) };
}

/// The `verr!` lines this test thread emitted since the last call, before the budget: what a test
/// asserts is that the code reported, not that a budget other tests share had room for it.
#[cfg(test)]
pub(crate) fn take_lines() -> Vec<String> {
    TEST_LINES.with(|lines| std::mem::take(&mut *lines.borrow_mut()))
}

/// Archives the previous session's `console.log` for any launch past the guard, lock held or not.
/// An `Unguarded` launch may rename a live instance's log, which keeps writing to the archive.
/// Nothing may open the sink before this runs; startup holds its verdicts until after.
pub(crate) fn adopt_session_log(_lock: &crate::platform::app_lock::AppLock) {
    let mut guard = FILE_SINK.lock().unwrap_or_else(|e| e.into_inner());
    debug_assert!(
        guard.is_none(),
        "a diagnostic opened the log before the session could rotate it"
    );
    adopt_leftover(&crate::state::cache_data_dir(), &mut guard);
    release_pending_panics(sink_dir(), &mut guard);
}

#[inline]
pub fn vlog(args: std::fmt::Arguments<'_>) {
    if log_level() < 1 {
        return;
    }
    print_log(args);
}

#[inline]
pub fn vlog2(args: std::fmt::Arguments<'_>) {
    if log_level() < 2 {
        return;
    }
    print_log(args);
}

#[inline]
pub fn vlog3(args: std::fmt::Arguments<'_>) {
    if log_level() < 3 {
        return;
    }
    print_log(args);
}

static ERR_STATE: AtomicU64 = AtomicU64::new(ERR_BURST as u64);
static ERR_MISSED: AtomicU32 = AtomicU32::new(0);

/// A hard failure with no other user-facing channel: never gated by `LOGS`, and it opens the sink
/// itself, so the trace survives at level 0. Being ungated is also what lets an untrusted caller
/// drive the disk at any level, and `console.log` rotates only at launch. The budget lives here
/// because three call sites had hand-rolled a guard and the fourth forgot it.
pub fn vlog_err(args: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    TEST_LINES.with(|lines| lines.borrow_mut().push(args.to_string()));
    let missed = match err_budget(budget_now_ms(), &ERR_STATE, &ERR_MISSED) {
        ErrBudget::Drop => return,
        ErrBudget::Write => 0,
        ErrBudget::WroteAfterMissing(missed) => missed,
    };
    ensure_file_sink();
    let now = local_now();
    let mut lines = if missed > 0 {
        compose_line(
            now,
            format_args!(
                "[LOG]    {missed} hard failures went unwritten while the budget was spent"
            ),
        )
    } else {
        String::new()
    };
    // One write for both: a stderr that blocks after the first would keep the second from the file.
    lines.push_str(&compose_line(now, args));
    emit(&lines);
}

/// The line a forced end leaves, once per process. Outside the budget, a flood of hard failures
/// just before cannot hide why the process ended.
pub(crate) fn vlog_forced_end(args: std::fmt::Arguments<'_>) {
    ensure_file_sink();
    emit(&compose_line(local_now(), args));
}

/// A hard failure its caller reports once, behind a flag of its own. Outside the budget: a flood
/// of other failures just before cannot drop the one line it gets.
pub(crate) fn vlog_err_once(args: std::fmt::Arguments<'_>) {
    #[cfg(test)]
    TEST_LINES.with(|lines| lines.borrow_mut().push(args.to_string()));
    ensure_file_sink();
    emit(&compose_line(local_now(), args));
}

fn local_now() -> OffsetDateTime {
    OffsetDateTime::now_local().unwrap_or_else(|_| OffsetDateTime::now_utc())
}

#[inline]
fn print_log(args: std::fmt::Arguments<'_>) {
    emit(&compose_line(local_now(), args));
}

fn emit(line: &str) {
    #[cfg(not(test))]
    let mut console = std::io::stderr();
    #[cfg(test)]
    let mut console = CapturedStderr;
    write_line(&mut console, &FILE_SINK, line);
}

/// The crate's only writer to stderr, and both writes are best effort. `eprint!` panics when
/// stderr outlives what it pointed at (a pipe whose reader exited, a full disk): an abort inside
/// a CEF callback, a dead task elsewhere, and the line never reaching `console.log`.
fn write_line(console: &mut impl Write, sink: &Mutex<Option<impl Write>>, line: &str) {
    // The file first: a stderr nobody reads blocks the write, and every logging thread behind it.
    {
        // Callers gate: vlog* by level, vlog_err, vlog_err_once and vlog_forced_end by opening
        // the sink.
        let mut guard = sink.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(file) = guard.as_mut() {
            let _ = file.write_all(line.as_bytes());
        }
    }
    let _ = console.write_all(line.as_bytes());
}

/// Libtest captures what `eprint!` prints, not what goes to `io::stderr()` directly: the lines a
/// test provokes stay out of the run's output, and a failing test shows them.
#[cfg(test)]
struct CapturedStderr;

#[cfg(test)]
#[expect(clippy::print_stderr)]
impl Write for CapturedStderr {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        eprint!("{}", String::from_utf8_lossy(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[macro_export]
macro_rules! vprintln {
    ($($arg:tt)*) => {
        $crate::logging::vlog(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! vprintln2 {
    ($($arg:tt)*) => {
        $crate::logging::vlog2(format_args!($($arg)*))
    };
}

#[macro_export]
macro_rules! vprintln3 {
    ($($arg:tt)*) => {
        $crate::logging::vlog3(format_args!($($arg)*))
    };
}

/// Ungated: the level decides how chatty the log is, not whether a failure is traced.
#[macro_export]
macro_rules! verr {
    ($($arg:tt)*) => {
        $crate::logging::vlog_err(format_args!($($arg)*))
    };
}

/// Effective level = the louder of the `LOGS` env floor and the persisted setting.
pub(crate) fn effective_level(env: u8, setting: u8) -> u8 {
    env.max(setting)
}

#[cfg(test)]
#[path = "../../tests/unit/logging.rs"]
mod tests;
