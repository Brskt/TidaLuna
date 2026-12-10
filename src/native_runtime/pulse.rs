//! Whether a Bun process still runs its loop. A probe goes out after a silence; a process whose
//! loop is blocked never answers it, while a slow async call on a live loop does not stop the
//! answer.

use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Silence while a reply is owed before a probe goes out.
    pub(crate) probe_after: Duration,
    /// How long an unanswered probe waits before the process is called frozen.
    pub(crate) silent_for: Duration,
    /// Silence before a probe when nothing is owed but the plugin has a module loaded.
    pub(crate) beat: Duration,
}

impl Limits {
    /// Generous: a process is called frozen only after a probe goes unanswered for `silent_for`.
    pub(crate) const DEFAULT: Limits = Limits {
        probe_after: Duration::from_secs(2),
        silent_for: Duration::from_secs(8),
        beat: Duration::from_secs(5),
    };
}

// A frozen process is named before the load it blocks times out on its own.
const _: () = assert!(
    Limits::DEFAULT.probe_after.as_millis() + Limits::DEFAULT.silent_for.as_millis()
        <= crate::plugins::manager::ACK_IDLE.as_millis()
);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Owed {
    /// Never armed and no reply owed: silence means nothing.
    Nothing,
    /// The plugin has a module loaded: a heartbeat only.
    Armed,
    /// At least one command waits for a reply.
    Waiting,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Beat {
    Quiet,
    Probe,
    Frozen,
}

pub(crate) struct Pulse {
    heard: Instant,
    probed: Option<Instant>,
}

impl Pulse {
    pub(crate) fn new(now: Instant) -> Self {
        Self {
            heard: now,
            probed: None,
        }
    }

    /// Any line from the process: its loop ran, whatever it answered.
    pub(crate) fn heard(&mut self, now: Instant) {
        self.heard = now;
        self.probed = None;
    }

    pub(crate) fn probed(&mut self, now: Instant) {
        self.probed = Some(now);
    }

    /// A frozen verdict counts from the probe's sending, not from the last line: a system sleep
    /// lengthens the silence without the process being at fault.
    pub(crate) fn judge(&self, now: Instant, owed: Owed, l: &Limits) -> Beat {
        let quiet_for = match owed {
            Owed::Nothing => return Beat::Quiet,
            Owed::Armed => l.beat,
            Owed::Waiting => l.probe_after,
        };
        match self.probed {
            Some(at) if now.saturating_duration_since(at) >= l.silent_for => Beat::Frozen,
            Some(_) => Beat::Quiet,
            None if now.saturating_duration_since(self.heard) >= quiet_for => Beat::Probe,
            None => Beat::Quiet,
        }
    }

    /// How long until `judge` can change on time alone. `None` when only a new command or an arming
    /// can change it: the watcher sleeps until woken.
    pub(crate) fn next_look(&self, now: Instant, owed: Owed, l: &Limits) -> Option<Duration> {
        let due = match (owed, self.probed) {
            (Owed::Nothing, _) => return None,
            (_, Some(at)) => at + l.silent_for,
            (Owed::Armed, None) => self.heard + l.beat,
            (Owed::Waiting, None) => self.heard + l.probe_after,
        };
        Some(due.saturating_duration_since(now))
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/pulse.rs"]
mod tests;
