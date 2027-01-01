//! What the sender of an operation gets back: its result later, or why it was not queued.

use super::BoxedFn;
use super::admission::{Refusal, Ticket};
use rusqlite::Connection;
use std::future::Future;
use std::pin::Pin;
use std::task::{Context, Poll};
use tokio::sync::oneshot;

/// Why an operation was not queued: refused at admission, or the queue had no room.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Unadmitted {
    Refused(Refusal),
    QueueFull,
}

impl From<Refusal> for Unadmitted {
    fn from(refusal: Refusal) -> Self {
        Self::Refused(refusal)
    }
}

impl From<QueueFull> for Unadmitted {
    fn from(_: QueueFull) -> Self {
        Self::QueueFull
    }
}

impl std::fmt::Display for Unadmitted {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Refused(refusal) => refusal.fmt(f),
            Self::QueueFull => QueueFull.fmt(f),
        }
    }
}

/// The queue had no room for an operation already admitted; the operation is dropped and its
/// ticket released.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct QueueFull;

impl std::fmt::Display for QueueFull {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the database queue is full")
    }
}

/// An admitted operation that never answered: the actor stopped, dropped it, or it panicked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Dropped;

impl std::fmt::Display for Dropped {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the database dropped the operation")
    }
}

/// The result of an admitted operation, ready once the actor has run it. Polling it again after
/// completion panics, as the underlying oneshot receiver does.
pub(crate) struct Reading<R>(oneshot::Receiver<R>);

impl<R> Future for Reading<R> {
    type Output = Result<R, Dropped>;

    fn poll(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Self::Output> {
        Pin::new(&mut self.get_mut().0)
            .poll(cx)
            .map_err(|_| Dropped)
    }
}

/// What the actor does, on its turn, with an operation whose caller stopped awaiting.
#[derive(Clone, Copy)]
pub(super) enum IfAbandoned {
    /// A read: nobody is left to use it.
    Skip,
    /// A write: dropping it would lose it silently.
    Run,
}

/// Wraps `f` for the actor to run, answering through the [`Reading`]. An admitted operation also
/// moves in its ticket, which goes back when `f` has run, is skipped, or is dropped unrun.
pub(super) fn packaged<F, R>(
    ticket: Option<Ticket>,
    if_abandoned: IfAbandoned,
    f: F,
) -> (BoxedFn, Reading<R>)
where
    F: FnOnce(&mut Connection, &mut Connection) -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = oneshot::channel();
    let run: BoxedFn = Box::new(move |plugins, settings| {
        if matches!(if_abandoned, IfAbandoned::Skip) && tx.is_closed() {
            return;
        }
        let result = f(plugins, settings);
        // Release the ticket before answering: the caller this wakes may admit the next operation
        // at once.
        drop(ticket);
        let _ = tx.send(result);
    });
    (run, Reading(rx))
}
