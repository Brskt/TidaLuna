//! Who may queue an operation the renderer waits on. Each source has its own allowance, counted in
//! operations and in the bytes of their requests, under a total for all of them: a plugin past its
//! own is refused at once, never waited for, and the queue it would have filled stays free.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

/// Operations one source may have waiting: an honest plugin firing a burst of writes without
/// awaiting them is served whole. A policy value, like the three constants below.
pub(crate) const PER_SOURCE_OPS: usize = 256;
/// Bytes of request one source may have waiting: a 1 MiB value and the one replacing it.
pub(crate) const PER_SOURCE_BYTES: usize = 2 << 20;
/// Operations all sources together may have waiting.
pub(crate) const TOTAL_OPS: usize = 3 * PER_SOURCE_OPS;
/// Bytes of request all sources together may have waiting: two full sources.
pub(crate) const TOTAL_BYTES: usize = 2 * PER_SOURCE_BYTES;

/// The weight of an operation whose bytes are bounded elsewhere, counted as a place only: weighed,
/// it could be refused to everyone by one plugin spending its own byte allowance and the page's.
pub(crate) const UNWEIGHED: usize = 0;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Refusal {
    /// The caller's own allowance is spent.
    SourceBusy,
    /// Every source together has spent the total.
    ActorBusy,
}

impl std::fmt::Display for Refusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::SourceBusy => "too many of this caller's database operations are waiting",
            Self::ActorBusy => "too many database operations are waiting",
        })
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
struct Load {
    ops: usize,
    bytes: usize,
}

impl Load {
    fn with(self, bytes: usize) -> Self {
        Self {
            ops: self.ops + 1,
            bytes: self.bytes.saturating_add(bytes),
        }
    }

    fn within(self, ops: usize, bytes: usize) -> bool {
        self.ops <= ops && self.bytes <= bytes
    }
}

/// What every source has waiting, and their total.
#[derive(Debug, Default)]
struct Ledger {
    /// A source leaves the map once nothing of it waits: the map grows with what waits, not with
    /// every plugin ever seen.
    per_source: HashMap<String, Load>,
    total: Load,
}

impl Ledger {
    fn admit(&mut self, source: &str, bytes: usize) -> Result<(), Refusal> {
        let own = self
            .per_source
            .get(source)
            .copied()
            .unwrap_or_default()
            .with(bytes);
        if !own.within(PER_SOURCE_OPS, PER_SOURCE_BYTES) {
            return Err(Refusal::SourceBusy);
        }
        let total = self.total.with(bytes);
        if !total.within(TOTAL_OPS, TOTAL_BYTES) {
            return Err(Refusal::ActorBusy);
        }
        self.per_source.insert(source.to_owned(), own);
        self.total = total;
        Ok(())
    }

    fn release(&mut self, source: &str, bytes: usize) {
        let release = |load: &mut Load| {
            load.ops = load.ops.saturating_sub(1);
            load.bytes = load.bytes.saturating_sub(bytes);
        };
        release(&mut self.total);
        if let Some(own) = self.per_source.get_mut(source) {
            release(own);
            if own.ops == 0 {
                self.per_source.remove(source);
            }
        }
    }
}

/// The allowances of every source, shared by every handle to the actor.
#[derive(Default, Clone)]
pub(crate) struct Admission(Arc<Mutex<Ledger>>);

impl Admission {
    fn locked(&self) -> MutexGuard<'_, Ledger> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// A place for one operation of `bytes` from `source`, held until the ticket drops.
    pub(crate) fn admit(&self, source: &str, bytes: usize) -> Result<Ticket, Refusal> {
        self.locked().admit(source, bytes)?;
        Ok(Ticket {
            admission: self.clone(),
            source: source.to_owned(),
            bytes,
        })
    }
}

/// One admitted operation's place. Moved into the operation, it is given back once the operation
/// has run, panicked, or been dropped unrun by a stopped actor.
pub(crate) struct Ticket {
    admission: Admission,
    source: String,
    bytes: usize,
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.admission.locked().release(&self.source, self.bytes);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/db/admission.rs"]
mod tests;
