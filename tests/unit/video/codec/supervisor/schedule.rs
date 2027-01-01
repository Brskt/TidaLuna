//! Tests for `src/video/codec/supervisor/schedule.rs`, attached by `#[path]`.

use super::*;
use crate::video::codec::supervisor::tests::{CLASSES, failed_phase, secs};
use std::path::PathBuf;

#[test]
fn a_demand_waits_out_the_floor_of_its_class() {
    use Why::Demand;
    let network = failed_phase(FailureClass::Network);
    let disk = failed_phase(FailureClass::Disk);

    // Network: the fixed floor, whatever backoff the timer is on.
    assert_eq!(
        plan(
            &network,
            true,
            true,
            Demand,
            false,
            Some(secs(299)),
            secs(1800)
        ),
        Plan::Hold
    );
    assert_eq!(
        plan(
            &network,
            true,
            true,
            Demand,
            false,
            Some(secs(300)),
            secs(1800)
        ),
        Plan::Verify
    );
    // The others ride the backoff the last attempt earned.
    assert_eq!(
        plan(&disk, true, true, Demand, false, Some(secs(30)), secs(120)),
        Plan::Hold
    );
    assert_eq!(
        plan(&disk, true, true, Demand, false, Some(secs(120)), secs(120)),
        Plan::Verify
    );
}

#[test]
fn only_a_due_timer_on_a_network_failure_verifies() {
    use Why::Timer;
    let network = failed_phase(FailureClass::Network);

    assert_eq!(
        plan(&network, true, true, Timer, true, None, FIRST_RETRY),
        Plan::Verify
    );
    // A stale wake-up must not beat a backoff a later attempt extended.
    assert_eq!(
        plan(&network, true, true, Timer, false, None, FIRST_RETRY),
        Plan::Hold
    );
    let refused = failed_phase(FailureClass::Refused);
    assert_eq!(
        plan(&refused, true, true, Timer, true, None, FIRST_RETRY),
        Plan::Hold
    );
}

/// Off and on is the manual retry of a failure no timer or demand would take again this soon.
#[test]
fn the_switch_retries_every_failure_class() {
    for class in CLASSES {
        assert_eq!(
            plan(
                &failed_phase(class),
                true,
                true,
                Why::Switch,
                false,
                Some(secs(1)),
                MAX_RETRY
            ),
            Plan::Verify,
            "{class:?}"
        );
    }
}

#[test]
fn a_ready_codec_is_verified_again_only_on_a_recheck() {
    let ready = Phase::Ready(PathBuf::from("codec"));
    for why in [Why::Boot, Why::Timer, Why::Demand, Why::Switch] {
        assert_eq!(
            plan(&ready, true, true, why, true, None, FIRST_RETRY),
            Plan::Hold,
            "{why:?}"
        );
    }
    assert_eq!(
        plan(&ready, true, true, Why::Recheck, false, None, FIRST_RETRY),
        Plan::Verify
    );
}

#[test]
fn the_switch_and_the_platform_come_before_any_phase() {
    let ready = Phase::Ready(PathBuf::from("codec"));
    assert_eq!(
        plan(&ready, false, true, Why::Demand, false, None, FIRST_RETRY),
        Plan::Off
    );
    assert_eq!(
        plan(
            &Phase::Starting,
            true,
            false,
            Why::Boot,
            false,
            None,
            FIRST_RETRY
        ),
        Plan::Unsupported
    );
    assert_eq!(
        plan(
            &Phase::Starting,
            true,
            true,
            Why::Boot,
            false,
            None,
            FIRST_RETRY
        ),
        Plan::Verify
    );
}
