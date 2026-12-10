//! A fixed number of slots, each held by the value that took it until that value drops.

use std::sync::atomic::{AtomicUsize, Ordering};

pub(crate) struct SlotPool {
    used: AtomicUsize,
    max: usize,
}

pub(crate) struct Slot(&'static SlotPool);

impl SlotPool {
    pub(crate) const fn new(max: usize) -> Self {
        Self {
            used: AtomicUsize::new(0),
            max,
        }
    }

    /// A slot, or `None` when all are held. Never counts past `max`, even for a moment.
    pub(crate) fn try_acquire(&'static self) -> Option<Slot> {
        self.used
            .try_update(Ordering::AcqRel, Ordering::Acquire, |n| {
                (n < self.max).then_some(n + 1)
            })
            .ok()
            .map(|_| Slot(self))
    }
}

impl Drop for Slot {
    fn drop(&mut self) {
        self.0.used.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/util/slot_pool.rs"]
mod tests;
