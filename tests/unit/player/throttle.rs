//! Tests for `src/player/throttle.rs`, attached to it by `#[path]`.

use super::*;

fn request(secs: f64) -> SeekRequest {
    SeekRequest { secs, gen_id: 1 }
}

#[test]
fn skips_wait_when_below_target_or_channel_seek_pending() {
    let cancel = AtomicBool::new(false);
    let (_tx, rx) = mpsc::channel::<SeekRequest>();

    // In-flight below target: no wait, not cancelled.
    assert!(matches!(
        throttle_decode_ahead(5, &AtomicU64::new(0), 10, &cancel, &rx, &PendingSeek::Idle),
        Throttled::Proceed
    ));
    // Consumer caught up: large sent total, but the delta is small.
    assert!(matches!(
        throttle_decode_ahead(
            100,
            &AtomicU64::new(95),
            10,
            &cancel,
            &rx,
            &PendingSeek::Idle
        ),
        Throttled::Proceed
    ));
    // Over target but a channel-arrived seek is pending (EOF-park case):
    // skipped for the caller's seek handler to run immediately.
    assert!(matches!(
        throttle_decode_ahead(
            100,
            &AtomicU64::new(0),
            10,
            &cancel,
            &rx,
            &PendingSeek::Live(request(3.0))
        ),
        Throttled::Proceed
    ));
}

#[test]
fn cancelled_while_over_target_returns_cancelled() {
    let cancel = AtomicBool::new(true);
    let (_tx, rx) = mpsc::channel::<SeekRequest>();
    assert!(matches!(
        throttle_decode_ahead(
            100,
            &AtomicU64::new(0),
            10,
            &cancel,
            &rx,
            &PendingSeek::Idle
        ),
        Throttled::Cancelled
    ));
}

#[test]
fn seek_during_wait_breaks_out_and_hands_the_seek_back() {
    let cancel = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<SeekRequest>();
    tx.send(request(42.0)).unwrap();
    let result = throttle_decode_ahead(
        100,
        &AtomicU64::new(0),
        10,
        &cancel,
        &rx,
        &PendingSeek::Idle,
    );
    assert!(matches!(result, Throttled::Seek(r) if r == request(42.0)));
}

#[test]
fn failed_initial_seek_retry_stays_throttled() {
    // A retried initial seek must NOT bypass the wait. The queued live seek
    // proves the wait was entered (caught and handed back) and keeps the
    // test sleep-free.
    let cancel = AtomicBool::new(false);
    let (tx, rx) = mpsc::channel::<SeekRequest>();
    tx.send(request(42.0)).unwrap();
    let result = throttle_decode_ahead(
        100,
        &AtomicU64::new(0),
        10,
        &cancel,
        &rx,
        &PendingSeek::Initial(request(5.0)),
    );
    assert!(matches!(result, Throttled::Seek(r) if r == request(42.0)));
}
