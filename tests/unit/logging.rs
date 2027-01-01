//! Tests for `src/logging/mod.rs`, attached to it by `#[path]`.

use super::*;
use std::fs;

static LOGGING_STATE: Mutex<()> = Mutex::new(());

/// libtest runs the crate in one process, several threads wide. A test that
/// mutates LOG_LEVEL or FILE_SINK races its neighbours and dirties the rest of
/// the run. Take this first; it serialises and restores.
struct LoggingState {
    _lock: std::sync::MutexGuard<'static, ()>,
    level: u8,
    sink: Option<File>,
}

impl LoggingState {
    fn acquire() -> Self {
        let _lock = LOGGING_STATE.lock().unwrap_or_else(|e| e.into_inner());
        // The ungated budget is process-wide, and every other test that trips a `verr!` spends
        // from it. A test asserting on what reached the sink has to start from a full one.
        ERR_STATE.store(u64::from(ERR_BURST), Ordering::Relaxed);
        ERR_MISSED.store(0, Ordering::Relaxed);
        Self {
            _lock,
            level: log_level(),
            sink: FILE_SINK.lock().unwrap_or_else(|e| e.into_inner()).take(),
        }
    }
}

impl Drop for LoggingState {
    fn drop(&mut self) {
        store_level(self.level);
        *FILE_SINK.lock().unwrap_or_else(|e| e.into_inner()) = self.sink.take();
    }
}

#[test]
fn hard_failures_write_at_level_zero_while_gated_logs_do_not() {
    let _state = LoggingState::acquire();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("console.log");
    let file = fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(&path)
        .unwrap();
    *FILE_SINK.lock().unwrap_or_else(|e| e.into_inner()) = Some(file);
    store_level(0);

    vlog(format_args!("gated-line-marker"));
    vlog_err(format_args!("hard-failure-marker"));

    let written = fs::read_to_string(&path).unwrap();
    assert!(
        written.contains("hard-failure-marker"),
        "a hard failure must reach console.log even at level 0"
    );
    assert!(
        !written.contains("gated-line-marker"),
        "a gated log must stay silent at level 0"
    );
}

/// Fails every write the way a stderr that outlived its pipe or its disk does.
struct DeadConsole(std::io::ErrorKind);

impl Write for DeadConsole {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(self.0.into())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Err(self.0.into())
    }
}

#[test]
fn a_dead_console_costs_the_line_neither_a_panic_nor_its_file_copy() {
    for kind in [
        std::io::ErrorKind::BrokenPipe,
        std::io::ErrorKind::StorageFull,
        std::io::ErrorKind::WouldBlock,
    ] {
        let sink = Mutex::new(Some(Vec::new()));
        write_line(&mut DeadConsole(kind), &sink, "[00:00:00:000] kept\n");
        assert_eq!(
            sink.into_inner().unwrap(),
            Some(b"[00:00:00:000] kept\n".to_vec()),
            "{kind:?}"
        );
    }
}
