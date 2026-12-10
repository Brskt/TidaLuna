//! Tests for `src/platform/clipboard.rs`, attached to it by `#[path]`.

use super::{MAX_WAITERS, Slot, WriteFault};
use crate::util::closable::CloseOnDrop;

/// A burst of writes leaves only the newest text waiting but keeps every caller: each promise
/// settles with the write of that text, not with its own ask.
#[test]
fn a_burst_keeps_the_newest_text_and_every_waiter() {
    let slot = Slot::default();
    let _first = slot.submit("a".into()).unwrap();
    let _second = slot.submit("b".into()).unwrap();

    let pending = slot.take().expect("a text waits");
    assert_eq!((pending.text.as_str(), pending.waiters.len()), ("b", 2));
}

/// A flood from a plugin must not pile up texts.
#[test]
fn callers_past_the_cap_are_refused() {
    let slot = Slot::default();
    let held: Vec<_> = (0..MAX_WAITERS)
        .map(|n| slot.submit(n.to_string()).unwrap())
        .collect();

    assert_eq!(slot.submit("over".into()).unwrap_err(), WriteFault::Busy);
    drop(held);
}

/// The owner can vanish by panicking too; the waiting plugin then gets an error instead of waiting
/// forever.
#[test]
fn a_gone_owner_fails_the_waiting_write_and_refuses_the_next() {
    let slot = Slot::default();
    let mut waiting = slot.submit("a".into()).unwrap();

    drop(CloseOnDrop::new(&slot.0));

    assert_eq!(
        waiting.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed),
        "its sender dropped"
    );
    assert!(matches!(
        slot.submit("b".into()),
        Err(WriteFault::NoOwner(_))
    ));
}
