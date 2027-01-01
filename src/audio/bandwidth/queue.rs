//! Answering the requests of one queue: from its bucket, or all at once when the governor ends.

use super::TokenRequest;
use super::bucket::TokenBucket;
use std::collections::VecDeque;

/// Serve a queue from its bucket and return the bytes granted. A `budget` caps them, for the head
/// a crossfade needs while the gate is shut. Oversized chunks span several ticks, a dropped
/// request is discarded unpaid, and an empty bucket ends the pass.
pub(super) fn serve_queue(
    queue: &mut VecDeque<TokenRequest>,
    bucket: &mut TokenBucket,
    bytes_acc: &mut u64,
    budget: Option<u64>,
) -> u64 {
    let mut granted = 0u64;
    while let Some(front) = queue.front_mut() {
        // A dropped `acquire()` future (seek cancelling the `select!`, `cancel_preload`
        // aborting the task) takes only the caller's receiver; the request stays ours.
        // Serving it spends real tokens on nobody and, since only the front is ever served,
        // blocks every live request behind it. Checked each pass, it can die at any tick.
        if front.reply.is_closed() {
            queue.pop_front();
            continue;
        }
        // The budget decides WHICH requests are served, never what fraction of one: a reply
        // only goes out at `remaining == 0`, so a request cut off part-paid leaves its caller
        // parked on bytes it was charged for, holding the head of the queue. Started requests
        // are driven to the end, overshooting the budget by at most one 16-64 KB chunk.
        let already_started = front.remaining < front.bytes;
        if !already_started && budget.is_some_and(|budget| granted >= budget) {
            break;
        }
        // A burst is one byte or more: a request still owed bytes takes at least one per
        // bite, and a request of none is answered by a bite of zero.
        let bite = (front.remaining as f64).min(bucket.burst()) as u32;
        if !bucket.try_consume(bite) {
            break; // Not enough tokens this tick
        }
        front.remaining -= bite;
        granted += bite as u64;
        if front.remaining == 0 {
            let req = queue.pop_front().unwrap();
            *bytes_acc += req.bytes as u64;
            let _ = req.reply.send(());
        }
    }
    granted
}

/// Drain a queue by granting full requested amounts (ungoverned fallback).
pub(super) fn drain_queue_ungoverned(queue: &mut VecDeque<TokenRequest>) {
    while let Some(req) = queue.pop_front() {
        let _ = req.reply.send(());
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/bandwidth/queue.rs"]
mod tests;
