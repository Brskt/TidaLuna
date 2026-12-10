//! Tests for `src/util/byte_cap.rs`, attached to it by `#[path]`.

use super::{ByteBudget, ByteGauge, OverCap};

/// Parallel parts of one load draw on one budget: together they never take more than its limit.
#[test]
fn a_shared_budget_never_hands_out_more_than_its_limit() {
    const LIMIT: u64 = 20_000;
    let budget = ByteBudget::new(LIMIT);
    let taken: u64 = std::thread::scope(|scope| {
        let readers: Vec<_> = (0..8)
            .map(|_| {
                let budget = budget.clone();
                scope.spawn(move || {
                    let mut taken = 0u64;
                    while budget.reserve(1).is_ok() {
                        taken += 1;
                    }
                    taken
                })
            })
            .collect();
        readers.into_iter().map(|r| r.join().unwrap()).sum()
    });
    assert_eq!(taken, LIMIT);
    assert_eq!(budget.admits(1), Err(OverCap { max: LIMIT }));
}

#[test]
fn a_gauge_refuses_past_its_limit_and_takes_back_what_is_dropped() {
    let gauge = ByteGauge::new(10);
    let first = gauge.hold(6).unwrap();
    assert!(gauge.hold(5).is_err(), "6 + 5 passes the cap");
    let _second = gauge.hold(4).unwrap();

    drop(first);
    assert!(gauge.hold(6).is_ok(), "the first one's bytes came back");
}
