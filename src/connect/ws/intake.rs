//! Which sockets the receiver's server keeps, and how its accept loop paces itself. Rules only:
//! the server does the IO.

use std::collections::{BTreeMap, HashMap};
use std::net::IpAddr;
use std::num::NonZeroUsize;
use std::time::Duration;

/// What seating an arriving socket costs.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Arrival {
    /// A seat was free.
    Take,
    /// The socket holding seat `0` lost it to the newcomer: the server ends that socket.
    Evict(u32),
}

/// The sockets the server holds, from their accept to their end, each under its source address.
/// A LAN peer is no one we know before it speaks, and admission is one message away for anyone.
/// The count is bounded without refusing newcomers, which keeps a flood from locking a phone out.
pub(crate) struct Roster {
    /// By socket id, ids being handed out in arrival order: iteration runs oldest first.
    seats: BTreeMap<u32, IpAddr>,
    total: NonZeroUsize,
}

impl Roster {
    pub(crate) fn new(total: NonZeroUsize) -> Self {
        Self {
            seats: BTreeMap::new(),
            total,
        }
    }

    /// Seats socket `id` from `ip`. When every seat is taken, the source holding the most pays
    /// with its oldest socket; a flood displaces its own sockets before any lighter source's.
    /// The seat is freed here, not when that socket is done ending: the bound holds meanwhile.
    pub(crate) fn arrive(&mut self, id: u32, ip: IpAddr) -> Arrival {
        let victim = if self.seats.len() >= self.total.get() {
            self.heaviest_sources_oldest()
        } else {
            None
        };
        let arrival = match victim {
            Some(victim) => {
                self.seats.remove(&victim);
                Arrival::Evict(victim)
            }
            None => Arrival::Take,
        };
        self.seats.insert(id, ip);
        arrival
    }

    /// Frees the seat of socket `id`, if an eviction has not already.
    pub(crate) fn leave(&mut self, id: u32) {
        self.seats.remove(&id);
    }

    /// The oldest socket of the source with the most seats; between equal sources, the one whose
    /// oldest socket came first.
    fn heaviest_sources_oldest(&self) -> Option<u32> {
        let mut sources: HashMap<IpAddr, (usize, u32)> = HashMap::new();
        for (&id, &ip) in &self.seats {
            sources
                .entry(ip)
                .and_modify(|(held, _)| *held += 1)
                .or_insert((1, id));
        }
        sources
            .into_values()
            .max_by(|(held_a, oldest_a), (held_b, oldest_b)| {
                held_a.cmp(held_b).then(oldest_b.cmp(oldest_a))
            })
            .map(|(_, oldest)| oldest)
    }
}

/// The pause after a failed `accept`, grown by each failure in a row. A lone failure (a peer's
/// reset before the accept) is retried at once, whereas a run of them (descriptors exhausted)
/// slows to one try a second instead of spinning a core. An accepted socket starts it over.
#[derive(Default)]
pub(crate) struct AcceptBackoff {
    streak: u32,
}

impl AcceptBackoff {
    const FIRST_PAUSE: Duration = Duration::from_millis(10);
    const MAX_PAUSE: Duration = Duration::from_secs(1);

    pub(crate) fn failed(&mut self) -> Duration {
        let pause = match self.streak {
            0 => Duration::ZERO,
            n => Self::FIRST_PAUSE
                .saturating_mul(1 << (n - 1).min(7))
                .min(Self::MAX_PAUSE),
        };
        self.streak = self.streak.saturating_add(1);
        pause
    }

    pub(crate) fn accepted(&mut self) {
        self.streak = 0;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/ws/intake.rs"]
mod tests;
