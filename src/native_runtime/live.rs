//! What a Bun process and Rust still owe each other: the commands waiting for a reply, and the
//! fetches it asked for. Closed once, when the process ends. After that nothing can be added: no
//! command waits on a reader that is gone and no fetch runs for a process that cannot read it.

use std::collections::HashMap;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::ending::{Gone, Retired};

pub(crate) type Reply = Result<serde_json::Value, String>;
pub(crate) type Rx = oneshot::Receiver<Reply>;

pub(crate) struct Waiting {
    pub(crate) tx: oneshot::Sender<Reply>,
}

/// The process has ended: the command was never sent.
#[derive(Debug)]
pub(crate) struct Closed;

/// Everything still owed at the close, for the closer to fail and cancel.
pub(crate) struct Drained {
    pub(crate) waiting: Vec<Waiting>,
    pub(crate) fetches: Vec<CancellationToken>,
}

/// How the process ended. Set once, by whoever closes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    Retired(Retired),
    Gone(Gone),
}

pub(crate) struct Live {
    fate: Option<Fate>,
    pending: HashMap<String, Waiting>,
    /// Keyed by the process's own `reqId`: two processes number theirs alike.
    fetches: HashMap<String, CancellationToken>,
}

impl Live {
    pub(crate) fn open() -> Self {
        Self {
            fate: None,
            pending: HashMap::new(),
            fetches: HashMap::new(),
        }
    }

    pub(crate) fn insert_fetch(
        &mut self,
        key: String,
        token: CancellationToken,
    ) -> Result<(), Closed> {
        if self.is_closed() {
            return Err(Closed);
        }
        self.fetches.insert(key, token);
        Ok(())
    }

    /// Cancels a fetch the process aborted.
    pub(crate) fn cancel_fetch(&mut self, key: &str) {
        if let Some(token) = self.fetches.remove(key) {
            token.cancel();
        }
    }

    /// Drops a fetch that finished on its own.
    pub(crate) fn forget_fetch(&mut self, key: &str) {
        self.fetches.remove(key);
    }

    pub(crate) fn insert_pending(&mut self, id: String, waiting: Waiting) -> Result<(), Closed> {
        if self.is_closed() {
            return Err(Closed);
        }
        self.pending.insert(id, waiting);
        Ok(())
    }

    pub(crate) fn take_pending(&mut self, id: &str) -> Option<Waiting> {
        self.pending.remove(id)
    }

    pub(crate) fn owes_replies(&self) -> bool {
        !self.pending.is_empty()
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.fate.is_some()
    }

    pub(crate) fn fate(&self) -> Option<Fate> {
        self.fate
    }

    /// `None` when already closed: the first closer alone fails what was owed, and its fate stands.
    pub(crate) fn close(&mut self, fate: Fate) -> Option<Drained> {
        if self.is_closed() {
            return None;
        }
        self.fate = Some(fate);
        Some(Drained {
            waiting: self.pending.drain().map(|(_, w)| w).collect(),
            fetches: self.fetches.drain().map(|(_, t)| t).collect(),
        })
    }
}
