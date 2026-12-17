//! What a Bun process and Rust still owe each other: the commands waiting for a reply, and the
//! fetches it asked for. Closed once, when the process ends. After that no command can be added: it
//! would wait on a reader that is gone.

use std::collections::HashMap;

use tokio::sync::oneshot;
use tokio_util::sync::CancellationToken;

use super::ending::{Gone, Retired};
use super::local_socket::Asks;

/// Connections to local sockets a process may have at once.
const MAX_SOCKETS: usize = 16;

pub(crate) type Reply = Result<serde_json::Value, String>;
pub(crate) type Rx = oneshot::Receiver<Reply>;

pub(crate) struct Waiting {
    pub(crate) tx: oneshot::Sender<Reply>,
}

/// The process has ended: the command was never sent.
#[derive(Debug)]
pub(crate) struct Closed;

/// How the process ended. Set once, by whoever closes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Fate {
    Retired(Retired),
    Gone(Gone),
}

pub(crate) struct Live {
    fate: Option<Fate>,
    pending: HashMap<String, Waiting>,
    /// For the process to cancel one, by the `reqId` it gave. It can give one twice, or none: the end
    /// of the process does not go through here.
    fetches: HashMap<String, CancellationToken>,
    /// By the process's own number. `None` once the process closed it, which still takes one of the
    /// [`MAX_SOCKETS`] places until its task ends.
    sockets: HashMap<u64, Option<Asks>>,
}

impl Live {
    pub(crate) fn open() -> Self {
        Self {
            fate: None,
            pending: HashMap::new(),
            fetches: HashMap::new(),
            sockets: HashMap::new(),
        }
    }

    /// False when the process has ended, has too many, or has this number in use.
    pub(super) fn insert_socket(&mut self, stream: u64, asks: Asks) -> bool {
        if self.is_closed()
            || self.sockets.len() >= MAX_SOCKETS
            || self.sockets.contains_key(&stream)
        {
            return false;
        }
        self.sockets.insert(stream, Some(asks));
        true
    }

    pub(super) fn socket(&self, stream: u64) -> Option<&Asks> {
        self.sockets.get(&stream)?.as_ref()
    }

    pub(super) fn close_socket(&mut self, stream: u64) {
        if let Some(asks) = self.sockets.get_mut(&stream) {
            *asks = None;
        }
    }

    #[cfg(test)]
    pub(super) fn has_sockets(&self) -> bool {
        !self.sockets.is_empty()
    }

    #[cfg(test)]
    pub(super) fn has_fetches(&self) -> bool {
        !self.fetches.is_empty()
    }

    /// The task of a connection has ended.
    pub(super) fn forget_socket(&mut self, stream: u64) {
        self.sockets.remove(&stream);
    }

    pub(crate) fn insert_fetch(&mut self, key: String, token: CancellationToken) {
        self.fetches.insert(key, token);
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

    /// The commands left for the closer to fail. `None` when already closed: the first closer alone
    /// fails them, and its fate stands.
    pub(crate) fn close(&mut self, fate: Fate) -> Option<Vec<Waiting>> {
        if self.is_closed() {
            return None;
        }
        self.fate = Some(fate);
        self.sockets.clear();
        Some(self.pending.drain().map(|(_, w)| w).collect())
    }
}
