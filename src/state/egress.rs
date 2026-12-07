//! What bounds a response a plugin's request reads: its body, and how many such requests run at
//! once.

use crate::util::byte_cap::{OverCap, bump_capped};
use std::sync::atomic::{AtomicUsize, Ordering};
use tokio::sync::{Semaphore, SemaphorePermit};
use tokio_util::sync::CancellationToken;

/// Why a capped body read stopped.
#[derive(Debug)]
pub(crate) enum ReadFault {
    Over(OverCap),
    /// A timeout included: the error stays typed, for a caller that tells a stall by it.
    Transport(reqwest::Error),
}

impl std::fmt::Display for ReadFault {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Over(cap) => write!(f, "the response {cap}"),
            Self::Transport(e) => e.fmt(f),
        }
    }
}

impl std::error::Error for ReadFault {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Over(cap) => Some(cap),
            Self::Transport(e) => Some(e),
        }
    }
}

/// `resp`'s whole body, refused as soon as it passes `max`. The frames come decompressed: a few
/// compressed bytes cannot grow past the cap in memory.
pub(crate) async fn read_capped(
    mut resp: reqwest::Response,
    max: usize,
) -> Result<Vec<u8>, ReadFault> {
    let mut buf = Vec::new();
    let mut total = 0u64;
    // Nothing awaits between two reads here, and nothing may: a client's `read_timeout` counts
    // that time too (reqwest 0.13.5).
    while let Some(chunk) = resp.chunk().await.map_err(ReadFault::Transport)? {
        total = bump_capped(total, chunk.len(), max as u64).map_err(ReadFault::Over)?;
        buf.extend_from_slice(&chunk);
    }
    Ok(buf)
}

/// Turns away a caller once `max_waiting` others already wait for a permit.
#[derive(Debug)]
pub(crate) struct PoolFull;

impl std::fmt::Display for PoolFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("too many requests are already waiting")
    }
}

impl std::error::Error for PoolFull {}

/// Why a caller got no permit.
#[derive(Debug)]
pub(crate) enum NotAdmitted {
    Full(PoolFull),
    /// The page left while the request still waited: nothing was sent.
    Cancelled,
}

impl std::fmt::Display for NotAdmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Full(full) => full.fmt(f),
            Self::Cancelled => f.write_str("the page left before a permit came"),
        }
    }
}

/// How many fetches of one class run at once. A permit comes before the fetch's own timeout
/// starts; time spent waiting is never time the source had.
pub(crate) struct Pool {
    permits: Semaphore,
    waiting: AtomicUsize,
    max_waiting: usize,
}

impl Pool {
    /// A pool whose callers all wait their turn, for callers already bounded before they get here.
    pub(crate) fn new(permits: usize) -> Self {
        Self::with_queue_cap(permits, usize::MAX)
    }

    /// A pool that refuses a caller rather than let a flood of waiting requests grow without end.
    pub(crate) fn with_queue_cap(permits: usize, max_waiting: usize) -> Self {
        Self {
            permits: Semaphore::new(permits),
            waiting: AtomicUsize::new(0),
            max_waiting,
        }
    }

    /// A permit, held until dropped. Dropping the future while it waits leaves the queue.
    pub(crate) async fn admit(&self) -> Result<SemaphorePermit<'_>, PoolFull> {
        if self.waiting.fetch_add(1, Ordering::AcqRel) >= self.max_waiting {
            self.waiting.fetch_sub(1, Ordering::AcqRel);
            return Err(PoolFull);
        }
        let _left = LeaveQueue(&self.waiting);
        Ok(self
            .permits
            .acquire()
            .await
            .expect("a pool never closes its semaphore"))
    }

    /// A permit as [`Pool::admit`] gives, unless `cancel` fires first. Only the wait races it: a
    /// request already admitted runs to its end, as a write sent before a reload must.
    pub(crate) async fn admit_unless(
        &self,
        cancel: &CancellationToken,
    ) -> Result<SemaphorePermit<'_>, NotAdmitted> {
        tokio::select! {
            biased;
            _ = cancel.cancelled() => Err(NotAdmitted::Cancelled),
            admitted = self.admit() => admitted.map_err(NotAdmitted::Full),
        }
    }
}

struct LeaveQueue<'a>(&'a AtomicUsize);

impl Drop for LeaveQueue<'_> {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::AcqRel);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/state/egress.rs"]
mod tests;
