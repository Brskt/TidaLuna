//! Telling a stalled render thread from one that waits on purpose.

use crate::player::exclusive::TAG;
use std::time::{Duration, Instant};

/// Event wait once the clock runs, and the ceiling for one legitimate render pass.
pub(in crate::player) const EVENT_WAIT_RUNNING_MS: u32 = 50;

/// Wall-clock accounting for the render loop: a span outlasting one event wait plus two
/// buffers is a stall. An iteration count cannot find one, saying how often the loop turned
/// and never where the time went.
pub(super) struct StallProbe {
    /// Longest span treated as normal, re-derived from the negotiated buffer: a driver
    /// realigning it moves the bar too.
    threshold: Duration,
    /// Start of the open span, or `None` while the loop waits for a command on purpose.
    since: Option<Instant>,
}

impl StallProbe {
    pub(super) fn new() -> Self {
        Self {
            threshold: Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS)),
            since: None,
        }
    }

    /// One full event wait plus two buffers: the longest the loop can legitimately spend
    /// between two laps is a wait that times out followed by a pass of work.
    pub(super) fn retune(&mut self, buffer_frames: u32, sample_rate: u32) {
        let buffer_ms = if sample_rate == 0 {
            0
        } else {
            u64::from(buffer_frames) * 1000 / u64::from(sample_rate)
        };
        self.threshold = Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS) + 2 * buffer_ms);
    }

    pub(super) fn arm(&mut self) {
        self.since = Some(Instant::now());
    }

    /// Close the span without judging it: a loop parked on an unbounded wait is not a
    /// stalled one, and measuring it would report every idle minute as a fault.
    pub(super) fn park(&mut self) {
        self.since = None;
    }

    /// How long the open span has run, when that is long enough to be a stall. `None`
    /// while parked, which is what keeps an intended wait from reading as one.
    fn overrun(&self, now: Instant) -> Option<Duration> {
        let elapsed = now.duration_since(self.since?);
        (elapsed >= self.threshold).then_some(elapsed)
    }

    pub(super) fn lap(&mut self, what: &str) {
        let now = Instant::now();
        let overrun = self.overrun(now);
        self.since = Some(now);
        if let Some(elapsed) = overrun {
            crate::vprintln!(
                "{TAG} stall: {what} held the render thread {}ms (over {}ms)",
                elapsed.as_millis(),
                self.threshold.as_millis()
            );
        }
    }
}

/// [`StallProbe`] attributes spans of the render loop; this attributes the individual
/// endpoint transitions inside them, which sit in helpers reached from paths that
/// hold no probe. The bar is the loop's own event-wait ceiling: past it, a driver call is
/// already costing audio.
///
/// `what` is `Display` rather than `&str` so a label composed per call arrives as
/// `format_args!` and stays unformatted for the calls that clear the bar, which is most of them.
pub(in crate::player) fn timed_endpoint<T>(
    what: impl std::fmt::Display,
    call: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let out = call();
    let elapsed = started.elapsed();
    if elapsed >= Duration::from_millis(u64::from(EVENT_WAIT_RUNNING_MS)) {
        crate::vprintln!("{TAG} endpoint {what} took {}ms", elapsed.as_millis());
    }
    out
}
