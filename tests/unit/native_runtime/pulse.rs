//! Tests for `src/native_runtime/pulse.rs`, attached to it by `#[path]`. Limits are passed in:
//! no production value is pinned here.

use std::time::{Duration, Instant};

use super::*;

const L: Limits = Limits {
    probe_after: Duration::from_millis(20),
    silent_for: Duration::from_millis(80),
    beat: Duration::from_millis(50),
};

fn ms(n: u64) -> Duration {
    Duration::from_millis(n)
}

// A slow call on a live loop must never be taken for a frozen one, and a frozen loop must be told
// from silence alone: a wrong verdict either kills a healthy plugin or leaves a dead one waited on.
#[test]
fn the_pulse_tells_a_silent_host_from_a_busy_one() {
    let start = Instant::now();
    for (owed, silence, probed_for, expected) in [
        (Owed::Nothing, ms(1000), None, Beat::Quiet),
        (Owed::Waiting, ms(10), None, Beat::Quiet),
        (Owed::Waiting, ms(20), None, Beat::Probe),
        (Owed::Armed, ms(20), None, Beat::Quiet),
        (Owed::Armed, ms(50), None, Beat::Probe),
        (Owed::Waiting, ms(500), Some(ms(79)), Beat::Quiet),
        (Owed::Waiting, ms(500), Some(ms(80)), Beat::Frozen),
    ] {
        let mut pulse = Pulse::new(start);
        let now = start + silence;
        if let Some(waited) = probed_for {
            pulse.probed(now - waited);
        }
        assert_eq!(
            pulse.judge(now, owed, &L),
            expected,
            "{owed:?}, silent {silence:?}, probed {probed_for:?} ago"
        );
    }

    let mut pulse = Pulse::new(start);
    pulse.probed(start + ms(20));
    pulse.heard(start + ms(30));
    assert_eq!(
        pulse.judge(start + ms(200), Owed::Armed, &L),
        Beat::Probe,
        "an answer after the probe clears it"
    );
}
