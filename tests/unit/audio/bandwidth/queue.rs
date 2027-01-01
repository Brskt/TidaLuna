//! Tests for `src/audio/bandwidth/queue.rs`, attached to it by `#[path]`.

use super::*;
use crate::audio::bandwidth::fixture::queued_preload;

/// A reply only goes out at `remaining == 0`; a request the budget cuts in half leaves its
/// caller parked on bytes it was already charged for, holding the head of the queue (the
/// only position either server looks at). The budget therefore decides WHICH requests
/// start, and a started one is finished whatever it costs.
#[test]
fn a_request_the_budget_cannot_fit_is_finished_rather_than_left_part_paid() {
    let (mut queue, mut rx) = queued_preload(100_000);
    let mut bucket = TokenBucket::new(1_000_000.0, 1_000_000.0);
    let mut served = 0u64;

    let granted = serve_queue(&mut queue, &mut bucket, &mut served, Some(40_000));

    assert_eq!(
        granted, 100_000,
        "the budget is overshot by the tail of one request, never by more"
    );
    assert!(queue.is_empty(), "nothing is left holding the head");
    assert!(
        rx.try_recv().is_ok(),
        "the downloader gets the bytes it was charged for"
    );
    assert_eq!(served, 100_000, "and they are counted once, on completion");
}

/// The overshoot is bounded by one request: once the budget is spent, the next request
/// waits rather than starting.
#[test]
fn a_request_that_has_not_started_waits_for_the_budget() {
    let (mut queue, mut rx) = queued_preload(16_000);
    let mut bucket = TokenBucket::new(1_000_000.0, 1_000_000.0);
    let mut served = 0u64;

    let granted = serve_queue(&mut queue, &mut bucket, &mut served, Some(0));

    assert_eq!(granted, 0, "no budget, no start");
    assert_eq!(queue.len(), 1, "it keeps its place for the next track");
    assert!(rx.try_recv().is_err());
}

/// A body can end on an empty data frame, and its download then asks for zero bytes. Its
/// caller waits on the reply with no timeout: a pass that left such a request unanswered
/// parked the download and every preload queued behind it, with no error anywhere.
#[test]
fn a_request_for_no_bytes_is_answered() {
    let (mut queue, mut rx) = queued_preload(0);
    let mut bucket = TokenBucket::new(1_000_000.0, 1_000_000.0);
    let mut served = 0u64;

    serve_queue(&mut queue, &mut bucket, &mut served, Some(40_000));

    assert!(rx.try_recv().is_ok(), "the download is released");
    assert!(queue.is_empty(), "and the head of the queue is free");
}
