use std::fs::File;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU8, AtomicU32, AtomicU64, Ordering};
use std::sync::{LazyLock, Mutex, OnceLock};
use time::{OffsetDateTime, UtcOffset};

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

fn open_console_log(dir: &Path) -> Option<File> {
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
fn sink_dir() -> Option<&'static Path> {
    crate::state::data_dir()
}

/// No file under test: a `verr!` a test provokes is read through `take_lines`, which a
/// `console.log` shared by every test of the process would only duplicate. The panic hook's tests
/// run in a child process of their own, whose parent names the directory to read back.
#[cfg(test)]
fn sink_dir() -> Option<&'static Path> {
    static CHILD: std::sync::OnceLock<Option<std::path::PathBuf>> = std::sync::OnceLock::new();
    CHILD
        .get_or_init(|| std::env::var_os(tests::CHILD_DIR).map(Into::into))
        .as_deref()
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

/// Archive the previous session's `console.log`, for the process that owns the
/// session and only for it.
///
/// The lock is the precondition, not decoration. Every process of this app
/// shares one data dir, so a CEF subprocess or a duplicate launch rotating here
/// would rename the file the surviving browser holds open, which succeeds
/// silently on Linux and on Windows alike; the survivor would go on writing
/// into the archive while `console.log` no longer existed. Neither of those two
/// ever holds the lock. A subprocess returns from `execute_process` and a
/// duplicate from the guard, both before it is taken.
///
/// Nothing may open the sink before this runs, an open sink being exactly what
/// makes the rotation stand down. A filled slot is therefore a caller out of
/// order and never a runtime condition, which is why startup keeps its verdicts
/// until here, `AppLock::report_channels` among them.
pub(crate) fn adopt_session_log(_lock: &crate::platform::app_lock::AppLock) {
    let mut guard = FILE_SINK.lock().unwrap_or_else(|e| e.into_inner());
    debug_assert!(
        guard.is_none(),
        "a diagnostic opened the log before the session could rotate it"
    );
    adopt_leftover(&crate::state::cache_data_dir(), &mut guard);
    release_pending_panics(sink_dir(), &mut guard);
}

/// The half that does not need the lock to be checked, an empty slot proving
/// this process holds no handle on the file about to be renamed. Held across the
/// rename so a `verr!` on another thread cannot open one midway.
fn adopt_leftover(dir: &Path, sink: &mut Option<File>) {
    if sink.is_some() {
        return;
    }
    rotate_console_log(dir);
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

/// Burst and window for the ungated path, taken from the Linux kernel's own `___ratelimit`
/// defaults (`DEFAULT_RATELIMIT_BURST`, `DEFAULT_RATELIMIT_INTERVAL`) rather than chosen here.
const ERR_BURST: u32 = 10;
const ERR_INTERVAL_MS: u64 = 5_000;

/// The monotonic origin the budget measures against. A wall clock would let a system-time change
/// re-arm the burst or freeze it.
static PROCESS_START: LazyLock<std::time::Instant> = LazyLock::new(std::time::Instant::now);

/// The window's start and the budget left move together in one word. Split across two atomics
/// they could not: two callers reading a spent budget both subtracted and wrapped the count past
/// `u32::MAX`, and two finding the window expired both granted a write. Budget in the low 16 bits.
const ERR_LEFT_BITS: u32 = 16;
const ERR_LEFT_MASK: u64 = (1 << ERR_LEFT_BITS) - 1;
const ERR_WINDOW_MASK: u64 = u64::MAX >> ERR_LEFT_BITS;
const _: () = assert!(ERR_BURST as u64 <= ERR_LEFT_MASK);

static ERR_STATE: AtomicU64 = AtomicU64::new(ERR_BURST as u64);
static ERR_MISSED: AtomicU32 = AtomicU32::new(0);

/// What the ungated path owes one caller. Three outcomes, so a named enum: the report is a write
/// as well, but one that has to carry what the silence cost.
enum ErrBudget {
    Write,
    /// First write past a window that had been spent, naming the lines it swallowed.
    WroteAfterMissing(u32),
    Drop,
}

/// The rule, kept free of IO so the budget can be exercised without a sink. Nothing but the
/// flood's own next call past a spent window ever reports what it dropped, which is what makes a
/// timer unnecessary.
fn err_budget(now_ms: u64, state: &AtomicU64, missed: &AtomicU32) -> ErrBudget {
    // Masking keeps a saturated clock from shifting into the budget's own bits.
    let now_ms = now_ms & ERR_WINDOW_MASK;
    // One compare-and-swap settles both halves: roll the window, or claim a unit from the one
    // standing. `try_update` retries until it wins: whoever succeeds is the only caller to
    // have acted on the value it read, which a load followed by a separate subtract cannot promise.
    let claimed = state.try_update(Ordering::Relaxed, Ordering::Relaxed, |packed| {
        if now_ms.saturating_sub(packed >> ERR_LEFT_BITS) >= ERR_INTERVAL_MS {
            return Some((now_ms << ERR_LEFT_BITS) | u64::from(ERR_BURST - 1));
        }
        // A plain decrement never borrows from the window, because the budget sits in the low bits.
        if packed & ERR_LEFT_MASK > 0 {
            return Some(packed - 1);
        }
        None
    });
    match claimed {
        // The word this caller replaced says which of the two it did. Reading the pre-image beats
        // a flag set inside the closure, which every retry would have to leave in step.
        Ok(previous) if now_ms.saturating_sub(previous >> ERR_LEFT_BITS) >= ERR_INTERVAL_MS => {
            ErrBudget::WroteAfterMissing(missed.swap(0, Ordering::Relaxed))
        }
        Ok(_) => ErrBudget::Write,
        Err(_) => {
            missed.fetch_add(1, Ordering::Relaxed);
            ErrBudget::Drop
        }
    }
}

fn budget_now_ms() -> u64 {
    u64::try_from(PROCESS_START.elapsed().as_millis()).unwrap_or(u64::MAX)
}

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

/// One timestamped line, its newline included.
///
/// The newline belongs to the buffer, not to the call that writes it. Several
/// processes of this app share one `console.log`, and `O_APPEND` makes each
/// WRITE atomic, not each line: emitting the text and the newline separately
/// interleaved four fifths of the lines under four concurrent writers.
fn compose_line(now: OffsetDateTime, args: std::fmt::Arguments<'_>) -> String {
    let mut line = format!(
        "[{:02}:{:02}:{:02}:{:03}] ",
        now.hour(),
        now.minute(),
        now.second(),
        now.millisecond(),
    );
    let mut sink = LineSink {
        start: line.len(),
        out: &mut line,
        full: false,
    };
    let written = std::fmt::Write::write_fmt(&mut sink, args);
    if sink.full {
        line.push_str(&format!(" ...(cut at {LINE_MAX} bytes)"));
    } else {
        // Short of the bound the sink never fails: an `Err` comes from a broken `Display`, which
        // `format!` also treats as a bug.
        written.expect("a Display implementation returned an error");
    }
    line.push('\n');
    line
}

/// The most one line's arguments may write, as journald's `LineMax`. A plugin picks many of the
/// strings logged, and a channel name can be hundreds of megabytes long.
pub(crate) const LINE_MAX: usize = 48 << 10;

/// Where the arguments of a line are written. A physical line of the log starts with a timestamp
/// only when `compose_line` made it: a plugin's method, URL or channel name cannot forge one.
struct LineSink<'a> {
    out: &'a mut String,
    /// Where the arguments begin, after the timestamp.
    start: usize,
    full: bool,
}

/// Marks the continuation of a value that spans several lines, such as a JS stack.
const CONTINUATION: &str = "  | ";

impl std::fmt::Write for LineSink<'_> {
    fn write_str(&mut self, text: &str) -> std::fmt::Result {
        for c in text.chars() {
            // Failing stops the formatter as well: a `{:?}` of a huge value would otherwise go on
            // escaping it piece by piece into a line that keeps none of it.
            if self.out.len() - self.start >= LINE_MAX {
                self.full = true;
                return Err(std::fmt::Error);
            }
            match c {
                '\n' => {
                    self.out.push('\n');
                    self.out.push_str(CONTINUATION);
                }
                '\t' => self.out.push('\t'),
                c if c.is_control() => self.out.extend(c.escape_default()),
                c if is_invisible_or_bidi(c) => self.out.extend(c.escape_unicode()),
                c => self.out.push(c),
            }
        }
        Ok(())
    }
}

/// Format characters a terminal does not show but obeys: bidi overrides reorder the line, line
/// separators break it, zero-width ones hide text inside it.
fn is_invisible_or_bidi(c: char) -> bool {
    matches!(
        c,
        '\u{061C}'
            | '\u{180E}'
            | '\u{200B}'..='\u{200F}'
            | '\u{2028}'..='\u{202E}'
            | '\u{2060}'..='\u{2064}'
            | '\u{2066}'..='\u{2069}'
            | '\u{FEFF}'
            | '\u{FFF9}'..='\u{FFFB}'
            | '\u{E0000}'..='\u{E007F}'
    )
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

/// Panics kept before the session log exists, and how many more were turned away.
struct PendingPanics {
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
fn keep_for_panics(file: &File) {
    if let Ok(clone) = file.try_clone() {
        let _ = PANIC_FILE.set(clone);
    }
}

fn take_pending_panics() -> Option<PendingPanics> {
    PENDING_PANICS
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .take()
}

fn flush_panics(file: &mut File, waiting: PendingPanics) {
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
fn release_pending_panics(dir: Option<&Path>, sink: &mut Option<File>) {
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
/// Reached only through `adopt_session_log`, which owns both preconditions: who
/// may rotate, and that nothing here holds the file yet. Unconditional for the
/// owning launch, archiving a leftover even when this session keeps logging
/// off.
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
#[path = "../tests/unit/logging.rs"]
mod tests;
