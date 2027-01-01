//! One step of the supervisor, from its plan to the phase it publishes, and what it remembers for
//! the next one.

use super::io::{Io, log_gate};
use super::schedule::{FIRST_RETRY, Plan, Why, next_retry_delay, plan};
use super::{Phase, Snapshot, Unavailable};
use crate::video::codec::FailureClass;
use crate::video::codec::install::Verified;

fn publish(tx: &tokio::sync::watch::Sender<Snapshot>, phase: Phase, enabled: bool) {
    tx.send_if_modified(|current| {
        if current.phase == phase && current.enabled == enabled {
            return false;
        }
        current.phase = phase;
        current.enabled = enabled;
        current.seq += 1;
        true
    });
}

/// The supervisor's memory, which only its task touches.
pub(super) struct Core<I: Io> {
    io: I,
    /// The backoff the last failure earned.
    wait: std::time::Duration,
    failures: u32,
    last_attempt: Option<tokio::time::Instant>,
    /// When the timer asks again; `None` for a class without one.
    pub(super) next_at: Option<tokio::time::Instant>,
    last_failure: Option<FailureClass>,
}

impl<I: Io> Core<I> {
    pub(super) fn new(io: I) -> Self {
        Self {
            io,
            wait: FIRST_RETRY,
            failures: 0,
            last_attempt: None,
            next_at: None,
            last_failure: None,
        }
    }

    /// One step, a panic anywhere in it ending as a published `Crashed` (the blocking closures
    /// re-raise theirs through `off_runtime`). The task keeps serving: dead, it would leave the
    /// last phase published for the rest of the process, a `Ready` whose file is gone included.
    pub(super) async fn step(
        &mut self,
        tx: &tokio::sync::watch::Sender<Snapshot>,
        wanted: bool,
        why: Why,
    ) {
        use futures_util::FutureExt;
        if let Err(payload) = std::panic::AssertUnwindSafe(self.run_step(tx, wanted, why))
            .catch_unwind()
            .await
        {
            self.crashed(tx, wanted, payload);
        }
    }

    async fn run_step(
        &mut self,
        tx: &tokio::sync::watch::Sender<Snapshot>,
        wanted: bool,
        why: Why,
    ) {
        let phase = tx.borrow().phase.clone();
        let since = self.last_attempt.map(|t| t.elapsed());
        let due = self
            .next_at
            .is_some_and(|t| tokio::time::Instant::now() >= t);
        match plan(
            &phase,
            wanted,
            self.io.target_known(),
            why,
            due,
            since,
            self.wait,
        ) {
            Plan::Hold => {}
            Plan::Off => {
                self.next_at = None;
                publish(tx, Phase::Unavailable(Unavailable::Off), wanted);
            }
            Plan::Unsupported => {
                publish(tx, Phase::Unavailable(Unavailable::Unsupported), wanted);
            }
            Plan::Verify => {
                if why == Why::Switch {
                    // The user's click is the manual retry: nothing remembered holds it back.
                    self.failures = 0;
                    self.wait = FIRST_RETRY;
                    self.last_attempt = None;
                    self.next_at = None;
                }
                if let Some(next) = self.settle(tx, wanted).await {
                    publish(tx, next, wanted);
                }
            }
        }
    }

    /// Verify, fetch if needed, probe. `None` when the runtime shut down underneath: nothing was
    /// decided or published.
    async fn settle(
        &mut self,
        tx: &tokio::sync::watch::Sender<Snapshot>,
        wanted: bool,
    ) -> Option<Phase> {
        self.last_attempt = Some(tokio::time::Instant::now());
        let path = match self.io.verify().await? {
            Verified::Installed(path) => path,
            Verified::Stuck(e) => {
                let err = anyhow::Error::from(e)
                    .context("the installed codec is unusable and cannot be replaced");
                return Some(self.failed(FailureClass::Disk, err));
            }
            // Both leave nothing at the path, which is what the fetch downloads onto.
            Verified::Absent | Verified::Removed => {
                publish(tx, Phase::Downloading, wanted);
                match self.io.fetch().await {
                    Ok(path) => path,
                    Err(e) => {
                        let class = e.class()?;
                        let err = anyhow::Error::from(e).context("codec install failed");
                        return Some(self.failed(class, err));
                    }
                }
            }
        };
        // A `Ready` the digest alone vouches for is loaded before it is believed, at every verify:
        // a library that hashes right but cannot load or start a decoder would otherwise disarm
        // the artwork filter for covers no decode can paint, and a recheck would prove nothing.
        if let Err(e) = self.io.probe(path.clone()).await? {
            let err = e.context("the codec does not load on this system");
            return Some(self.failed(FailureClass::Unloadable, err));
        }
        self.last_failure = None;
        self.failures = 0;
        self.wait = FIRST_RETRY;
        self.next_at = None;
        Some(Phase::Ready(path))
    }

    /// Published before anything is logged, since the logger may be what panicked, and the log
    /// is guarded itself: a second panic there must not end the task the first one spared.
    fn crashed(
        &mut self,
        tx: &tokio::sync::watch::Sender<Snapshot>,
        wanted: bool,
        payload: Box<dyn std::any::Any + Send>,
    ) {
        // A panic before `settle` stamped it would leave `None`, which `plan` reads as a floor
        // already passed.
        self.last_attempt = Some(tokio::time::Instant::now());
        let gate = log_gate(self.last_failure, FailureClass::Crashed);
        let phase = self.record_failure(FailureClass::Crashed);
        publish(tx, phase, wanted);
        let cause = crate::connect::runtime::panic_payload_to_string(payload);
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            self.io.report(
                gate,
                anyhow::anyhow!("a codec supervisor step panicked: {cause}"),
            );
        }));
    }

    fn failed(&mut self, class: FailureClass, err: anyhow::Error) -> Phase {
        self.io.report(log_gate(self.last_failure, class), err);
        self.record_failure(class)
    }

    fn record_failure(&mut self, class: FailureClass) -> Phase {
        self.last_failure = Some(class);
        self.wait = if self.failures == 0 {
            FIRST_RETRY
        } else {
            next_retry_delay(self.wait)
        };
        self.failures += 1;
        self.next_at = class
            .timer()
            .then(|| tokio::time::Instant::now() + self.wait);
        Phase::Unavailable(Unavailable::Failed(class))
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/video/codec/supervisor/step.rs"]
mod tests;
