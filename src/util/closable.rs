use std::marker::PhantomData;
use std::ops::Deref;
use std::sync::{Condvar, Mutex, MutexGuard};

/// State drained by one consumer and closed when that consumer goes: later deposits are refused
/// and what waited is dropped, which lets callers see the loss instead of waiting forever.
pub(crate) struct Closable<S> {
    inner: Mutex<Inner<S>>,
    ready: Condvar,
}

struct Inner<S> {
    state: S,
    closed: bool,
}

impl<S: Default> Default for Closable<S> {
    fn default() -> Self {
        Self {
            inner: Mutex::new(Inner {
                state: S::default(),
                closed: false,
            }),
            ready: Condvar::new(),
        }
    }
}

impl<S: Default> Closable<S> {
    fn locked(&self) -> MutexGuard<'_, Inner<S>> {
        self.inner.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(crate) fn is_closed(&self) -> bool {
        self.locked().closed
    }

    /// Folds `item` in under the lock, then wakes the consumer; once closed, hands `item` back.
    /// `fold` runs under the lock; the caller answers with its result after the lock is released.
    pub(crate) fn deposit<T, R>(&self, item: T, fold: impl FnOnce(&mut S, T) -> R) -> Result<R, T> {
        let mut inner = self.locked();
        if inner.closed {
            return Err(item);
        }
        let folded = fold(&mut inner.state, item);
        drop(inner);
        self.ready.notify_one();
        Ok(folded)
    }

    /// Runs `f` on the state under the lock, for the consumer; never waits for a deposit.
    pub(crate) fn with<R>(&self, f: impl FnOnce(&mut S) -> R) -> R {
        f(&mut self.locked().state)
    }

    /// Blocks until `take` yields; `None` once closed with nothing left to take.
    pub(crate) fn wait_for<R>(&self, mut take: impl FnMut(&mut S) -> Option<R>) -> Option<R> {
        let mut inner = self.locked();
        loop {
            if let Some(taken) = take(&mut inner.state) {
                return Some(taken);
            }
            if inner.closed {
                return None;
            }
            inner = self.ready.wait(inner).unwrap_or_else(|e| e.into_inner());
        }
    }

    /// Drops what waited after releasing the lock: that drop may answer a caller, who may take
    /// the lock again.
    pub(crate) fn close(&self) {
        let stranded = {
            let mut inner = self.locked();
            inner.closed = true;
            std::mem::take(&mut inner.state)
        };
        self.ready.notify_all();
        drop(stranded);
    }
}

/// Closes its [`Closable`] however the consumer leaves, unwinding included. A consumer thread
/// borrows the `Closable`; a consumer task owns an `Arc` moved into it, and a task never polled
/// still closes it.
pub(crate) struct CloseOnDrop<S: Default, P: Deref<Target = Closable<S>>>(
    P,
    PhantomData<fn() -> S>,
);

impl<S: Default, P: Deref<Target = Closable<S>>> CloseOnDrop<S, P> {
    pub(crate) fn new(closable: P) -> Self {
        Self(closable, PhantomData)
    }

    pub(crate) fn get(&self) -> &Closable<S> {
        &self.0
    }
}

impl<S: Default, P: Deref<Target = Closable<S>>> Drop for CloseOnDrop<S, P> {
    fn drop(&mut self) {
        self.0.close();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/util/closable.rs"]
mod tests;
