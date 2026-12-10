use std::sync::Mutex;

/// The newest of a repeatedly declared value, for one consumer that acts only on the newest.
/// `put` returns true when the slot was empty, the only time the caller owes the consumer a
/// wake-up; a flood of declarations queues one. Only that consumer may `take`, or a value is lost.
pub(crate) struct LatestSlot<T>(Mutex<Option<T>>);

impl<T> Default for LatestSlot<T> {
    fn default() -> Self {
        Self(Mutex::new(None))
    }
}

impl<T> LatestSlot<T> {
    /// Replaces what the slot holds; true when it held nothing.
    pub(crate) fn put(&self, value: T) -> bool {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .replace(value)
            .is_none()
    }

    /// Taken before the work it names: a declaration made during that work finds the slot empty and
    /// wakes the consumer again.
    pub(crate) fn take(&self) -> Option<T> {
        self.0.lock().unwrap_or_else(|e| e.into_inner()).take()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/util/latest_slot.rs"]
mod tests;
