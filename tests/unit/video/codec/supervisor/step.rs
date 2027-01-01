//! Tests for `src/video/codec/supervisor/step.rs`, attached by `#[path]`.

use super::*;
use crate::video::codec::supervisor::tests::failed_phase;

#[test]
fn only_a_change_moves_the_sequence() {
    let (tx, rx) = tokio::sync::watch::channel(Snapshot {
        seq: 0,
        enabled: true,
        phase: Phase::Starting,
    });

    publish(&tx, Phase::Downloading, true);
    assert_eq!(rx.borrow().seq, 1);
    publish(&tx, Phase::Downloading, true);
    assert_eq!(rx.borrow().seq, 1, "the same snapshot again is no news");
    publish(&tx, failed_phase(FailureClass::Network), true);
    assert_eq!(rx.borrow().seq, 2);
    // The switch alone is news: the page reads its position from the echo.
    publish(&tx, failed_phase(FailureClass::Network), false);
    assert_eq!(rx.borrow().seq, 3);
    assert!(!rx.borrow().enabled);
}
