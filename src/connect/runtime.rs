//! Structured task management for the connect module.
//!
//! `TaskGroup` owns every async task spawned on behalf of the module and
//! reports a classified outcome for each one at shutdown: completed, panicked,
//! or aborted when still running past its deadline. A group dropped without
//! `shutdown`, its owner aborted or unwound by a panic, cancels its token and
//! aborts its tasks, as a `JoinSet` does: a crash in one subsystem cannot
//! leave orphan tasks holding network sockets or locks.

// Panic reporting via JoinError::into_panic only works when the binary is
// compiled with panic = "unwind"; panic = "abort" terminates the process
// before tokio can classify the join outcome. scripts/check-panic-profile.sh
// guards Cargo.toml against profile regressions at the repo level.
const _: () = assert!(
    cfg!(panic = "unwind"),
    "src/connect/runtime.rs requires panic = \"unwind\" for ShutdownReport.panicked accounting",
);

use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::future::Future;
use std::sync::Mutex;
use std::time::Duration;

use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

#[derive(Debug)]
pub enum SpawnError {
    /// `shutdown` has been called; no further tasks may be spawned.
    GroupClosed,
    /// Another task with the same name is already tracked.
    DuplicateName(&'static str),
}

impl std::fmt::Display for SpawnError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            SpawnError::GroupClosed => f.write_str("TaskGroup is closed, cannot spawn"),
            SpawnError::DuplicateName(n) => write!(f, "task name '{n}' is already tracked"),
        }
    }
}

impl std::error::Error for SpawnError {}

/// Final classification of every task tracked by a `TaskGroup` after
/// `shutdown` returns.
#[derive(Debug, Default)]
pub struct ShutdownReport {
    pub graceful_completed: Vec<&'static str>,
    pub aborted: Vec<&'static str>,
    pub panicked: Vec<(&'static str, String)>,
}

pub struct TaskGroup {
    tracker: TaskTracker,
    cancel: CancellationToken,
    records: Mutex<HashMap<&'static str, JoinHandle<()>>>,
}

impl TaskGroup {
    pub fn new() -> Self {
        Self {
            tracker: TaskTracker::new(),
            cancel: CancellationToken::new(),
            records: Mutex::new(HashMap::new()),
        }
    }

    /// Shared cancellation token. Long-running tasks should `select!` on this
    /// to observe graceful shutdown before `abort()` is issued.
    pub fn cancel_token(&self) -> CancellationToken {
        self.cancel.clone()
    }

    /// Spawn a named async task. The name is used for the `ShutdownReport`
    /// classification and must be unique within the group.
    pub fn spawn<F>(&self, name: &'static str, fut: F) -> Result<(), SpawnError>
    where
        F: Future<Output = ()> + Send + 'static,
    {
        let mut records = self.records.lock().unwrap_or_else(|e| e.into_inner());
        // Read under the lock: a task recorded here is one `shutdown` still drains.
        if self.tracker.is_closed() {
            return Err(SpawnError::GroupClosed);
        }
        match records.entry(name) {
            Entry::Occupied(_) => Err(SpawnError::DuplicateName(name)),
            Entry::Vacant(slot) => {
                slot.insert(self.tracker.spawn(fut));
                Ok(())
            }
        }
    }

    /// Two-phase shutdown:
    /// 1. Close the spawn gate, cancel the shared token, wait up to
    ///    `graceful_timeout` for cooperating tasks to exit.
    /// 2. Abort whatever is still running, drain JoinHandles, classify each
    ///    task by how its handle resolves.
    pub async fn shutdown(&self, graceful_timeout: Duration) -> ShutdownReport {
        self.tracker.close();
        self.cancel.cancel();

        let _ = tokio::time::timeout(graceful_timeout, self.tracker.wait()).await;

        let mut report = ShutdownReport::default();

        let records: Vec<(&'static str, JoinHandle<()>)> = {
            let mut map = self.records.lock().unwrap_or_else(|e| e.into_inner());
            map.drain().collect()
        };

        for (name, handle) in records {
            // A no-op on a task that already ended.
            handle.abort();
            match handle.await {
                Ok(()) => report.graceful_completed.push(name),
                Err(join_err) => match join_err.try_into_panic() {
                    Ok(payload) => report
                        .panicked
                        .push((name, panic_payload_to_string(payload))),
                    Err(_) => report.aborted.push(name),
                },
            }
        }

        report
    }
}

/// A group dropped without `shutdown` (its owner aborted) takes its tasks with it: detached,
/// they would keep what they hold, a listener's port among it.
impl Drop for TaskGroup {
    fn drop(&mut self) {
        self.cancel.cancel();
        let records = self.records.get_mut().unwrap_or_else(|e| e.into_inner());
        for handle in records.values() {
            handle.abort();
        }
    }
}

impl Default for TaskGroup {
    fn default() -> Self {
        Self::new()
    }
}

pub(crate) fn panic_payload_to_string(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&'static str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/connect/runtime.rs"]
mod tests;
