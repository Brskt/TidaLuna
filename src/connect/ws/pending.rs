//! Registry of in-flight WS request futures.
//!
//! When the client issues a request with a `requestId`, a oneshot channel is
//! registered here. When the peer's response arrives with the matching
//! `requestId`, the response value is forwarded back to the awaiting caller.

use std::collections::HashMap;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};

use tokio::sync::oneshot;

/// Requests of one connection awaiting their answer at once. Each holds a task and a renderer
/// callback: a plugin looping commands at a device that does not answer is refused past it.
pub(crate) const MAX_IN_FLIGHT: usize = 64;

/// What became of a response handed to `resolve`.
pub(crate) enum Resolution {
    /// The request waiting on it took it.
    Delivered,
    /// No request takes it (none has its id, or its caller is gone): it is handed back.
    Unclaimed(serde_json::Value),
}

pub(crate) struct PendingRequests {
    next_id: AtomicU32,
    pending: Mutex<HashMap<u32, oneshot::Sender<serde_json::Value>>>,
}

/// A request's place in the registry, given back when its holder drops it, answered or not.
pub(crate) struct Registered {
    id: u32,
    pending: Arc<PendingRequests>,
}

impl Registered {
    pub(crate) fn id(&self) -> u32 {
        self.id
    }
}

impl Drop for Registered {
    fn drop(&mut self) {
        self.pending.remove(self.id);
    }
}

impl PendingRequests {
    pub fn new() -> Self {
        Self {
            next_id: AtomicU32::new(0),
            pending: Mutex::new(HashMap::new()),
        }
    }

    /// A place for a new request and the receiver of its answer, or `None` while
    /// [`MAX_IN_FLIGHT`] requests await theirs.
    pub fn register(
        self: &Arc<Self>,
    ) -> Option<(Registered, oneshot::Receiver<serde_json::Value>)> {
        let mut pending = self.pending.lock().unwrap_or_else(|e| e.into_inner());
        if pending.len() >= MAX_IN_FLIGHT {
            return None;
        }
        let id = self
            .next_id
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let (tx, rx) = oneshot::channel();
        pending.insert(id, tx);
        let place = Registered {
            id,
            pending: self.clone(),
        };
        Some((place, rx))
    }

    pub fn resolve(&self, request_id: u32, response: serde_json::Value) -> Resolution {
        let waiting = self
            .pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
        match waiting {
            Some(tx) => match tx.send(response) {
                Ok(()) => Resolution::Delivered,
                Err(response) => Resolution::Unclaimed(response),
            },
            None => Resolution::Unclaimed(response),
        }
    }

    fn remove(&self, request_id: u32) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .remove(&request_id);
    }

    pub fn fail_all(&self) {
        self.pending
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clear();
    }
}
