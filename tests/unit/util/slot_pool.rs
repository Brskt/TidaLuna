//! Tests for `src/util/slot_pool.rs`, attached to it by `#[path]`.

use super::SlotPool;

/// A leak would leave every later taker refused, silently.
#[test]
fn a_dropped_slot_is_free_for_the_next_taker() {
    static POOL: SlotPool = SlotPool::new(2);
    let first = POOL.try_acquire().expect("a free slot");
    let _second = POOL.try_acquire().expect("a free slot");
    assert!(POOL.try_acquire().is_none());

    drop(first);

    assert!(POOL.try_acquire().is_some());
}
