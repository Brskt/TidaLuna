use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

/// A running total refused for passing its cap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct OverCap {
    pub(crate) max: u64,
}

impl std::fmt::Display for OverCap {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "exceeds the {}-byte cap", self.max)
    }
}

impl std::error::Error for OverCap {}

/// `running + add`, refused past `max`. The sum saturates: a huge `add` cannot wrap back under
/// the cap.
pub(crate) fn bump_capped(running: u64, add: usize, max: u64) -> Result<u64, OverCap> {
    let next = running.saturating_add(add as u64);
    if next > max {
        return Err(OverCap { max });
    }
    Ok(next)
}

/// The bytes one load may receive, shared by every body it opens: reconnects, restarts and
/// parallel parts all draw on the same total.
#[derive(Debug, Clone)]
pub(crate) struct ByteBudget {
    spent: Arc<AtomicU64>,
    limit: u64,
}

impl ByteBudget {
    pub(crate) fn new(limit: u64) -> Self {
        Self {
            spent: Arc::new(AtomicU64::new(0)),
            limit,
        }
    }

    /// Takes `add` bytes, or refuses without spending any. The compare-and-swap judges the very
    /// total it replaces: concurrent readers never pass the limit together.
    pub(crate) fn reserve(&self, add: usize) -> Result<(), OverCap> {
        self.spent
            .try_update(Ordering::Relaxed, Ordering::Relaxed, |spent| {
                bump_capped(spent, add, self.limit).ok()
            })
            .map(|_| ())
            .map_err(|_| OverCap { max: self.limit })
    }

    /// Refuses a body that declares more than remains, before any of it is read. A quick refusal
    /// only, on a total other readers may be moving: [`Self::reserve`] is what holds the limit.
    pub(crate) fn admits(&self, declared: u64) -> Result<(), OverCap> {
        let remaining = self
            .limit
            .saturating_sub(self.spent.load(Ordering::Relaxed));
        if declared > remaining {
            return Err(OverCap { max: self.limit });
        }
        Ok(())
    }
}

/// Caps the bytes held at once by holders that each give theirs back (what a queue retains); a
/// count alone would let a few large requests through.
pub(crate) struct ByteGauge {
    held: AtomicU64,
    limit: u64,
}

impl ByteGauge {
    pub(crate) const fn new(limit: u64) -> Self {
        Self {
            held: AtomicU64::new(0),
            limit,
        }
    }

    /// Holds `bytes` until the guard drops, or refuses without holding any.
    pub(crate) fn hold(&self, bytes: usize) -> Result<Held<'_>, OverCap> {
        self.held
            .try_update(Ordering::AcqRel, Ordering::Acquire, |held| {
                bump_capped(held, bytes, self.limit).ok()
            })
            .map(|_| Held {
                gauge: self,
                bytes: bytes as u64,
            })
            .map_err(|_| OverCap { max: self.limit })
    }
}

/// Bytes a [`ByteGauge`] holds for one holder, given back on drop.
pub(crate) struct Held<'a> {
    gauge: &'a ByteGauge,
    bytes: u64,
}

impl Drop for Held<'_> {
    fn drop(&mut self) {
        self.gauge.held.fetch_sub(self.bytes, Ordering::AcqRel);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/util/byte_cap.rs"]
mod tests;
