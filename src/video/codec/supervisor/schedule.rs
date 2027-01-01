//! What a step has to do, and how long each failure waits for its next attempt. No clock is read
//! here.

use super::{Phase, Unavailable};
use crate::video::codec::FailureClass;

pub(super) const FIRST_RETRY: std::time::Duration = std::time::Duration::from_secs(30);
const MAX_RETRY: std::time::Duration = std::time::Duration::from_secs(30 * 60);

/// Doubles up to `MAX_RETRY`, then holds: a machine offline for the day costs one request per
/// half hour.
pub(super) fn next_retry_delay(delay: std::time::Duration) -> std::time::Duration {
    delay.saturating_mul(2).min(MAX_RETRY)
}

/// How often a demand may ask again after a `Network` failure. A fixed floor rather than the
/// backoff, since a demand proves TIDAL's network works yet says nothing of Cisco's host (a
/// firewall blocks it while TIDAL loads). It spaces the demands only: the timer keeps its own
/// backoff, whose first attempts come closer together than this.
const NETWORK_DEMAND_FLOOR: std::time::Duration = std::time::Duration::from_secs(5 * 60);

impl FailureClass {
    /// Only a lost network heals by itself; only it has a timer asking again.
    pub(super) fn timer(self) -> bool {
        match self {
            Self::Network => true,
            Self::Refused | Self::Corrupt | Self::Disk | Self::Unloadable | Self::Crashed => false,
        }
    }

    /// How long after the last attempt a demand may attempt again, `wait` being the backoff that
    /// attempt earned.
    fn demand_floor(self, wait: std::time::Duration) -> std::time::Duration {
        match self {
            Self::Network => NETWORK_DEMAND_FLOOR,
            // An attempt may cost a download, a hash or a load: it rides the backoff. A load that
            // failed may have met a passing state (no file descriptor left, a scanner's lock).
            Self::Refused | Self::Corrupt | Self::Disk | Self::Unloadable | Self::Crashed => wait,
        }
    }
}

/// What woke the supervisor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Why {
    Boot,
    Timer,
    /// A cover job asking, or a request the artwork filter armed for.
    Demand,
    /// A decode could not load the file this phase called ready.
    Recheck,
    /// The user moved the switch: the manual retry of any failure.
    Switch,
}

/// What a step does. A named enum: `plan` is a table the tests read whole.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Plan {
    Off,
    Unsupported,
    Verify,
    Hold,
}

/// `due`: the timer's own deadline has passed; a stale wake-up cannot beat a backoff a later
/// attempt extended. `since`: time since the last attempt, whoever made it. `wait`: the backoff
/// that attempt earned.
pub(super) fn plan(
    phase: &Phase,
    wanted: bool,
    target_known: bool,
    why: Why,
    due: bool,
    since: Option<std::time::Duration>,
    wait: std::time::Duration,
) -> Plan {
    if !wanted {
        return Plan::Off;
    }
    if !target_known {
        return Plan::Unsupported;
    }
    match phase {
        Phase::Starting | Phase::Unavailable(Unavailable::Off) => Plan::Verify,
        Phase::Downloading | Phase::Unavailable(Unavailable::Unsupported) => Plan::Hold,
        Phase::Ready(_) => match why {
            Why::Recheck => Plan::Verify,
            Why::Boot | Why::Timer | Why::Demand | Why::Switch => Plan::Hold,
        },
        Phase::Unavailable(Unavailable::Failed(class)) => match why {
            // An off and an on the task read as one level still ask for the retry.
            Why::Switch => Plan::Verify,
            Why::Timer if class.timer() && due => Plan::Verify,
            Why::Demand if since.is_none_or(|d| d >= class.demand_floor(wait)) => Plan::Verify,
            Why::Boot | Why::Timer | Why::Demand | Why::Recheck => Plan::Hold,
        },
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/video/codec/supervisor/schedule.rs"]
mod tests;
