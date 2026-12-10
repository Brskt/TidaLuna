//! Tests for `src/util/closable.rs`, attached to it by `#[path]`.

use std::sync::{Arc, mpsc};
use std::time::Duration;

use super::{Closable, CloseOnDrop};

/// Answers a caller when dropped, the way a reply does: it takes the lock again to read the state.
struct Reply(Arc<Closable<Option<Reply>>>, mpsc::Sender<bool>);

impl Drop for Reply {
    fn drop(&mut self) {
        let _ = self.1.send(self.0.is_closed());
    }
}

/// A waiting reply that takes the lock again in its drop would hang the consumer's exit if it were
/// dropped under the lock.
#[test]
fn what_waited_is_dropped_outside_the_lock() {
    let slot: Arc<Closable<Option<Reply>>> = Arc::default();
    let (heard_tx, heard) = mpsc::channel();
    let reply = Reply(slot.clone(), heard_tx);
    assert!(
        slot.deposit(reply, |waiting, reply| waiting.replace(reply))
            .is_ok()
    );

    let closer = slot.clone();
    std::thread::spawn(move || closer.close());

    assert_eq!(
        heard.recv_timeout(Duration::from_secs(10)),
        Ok(true),
        "the reply was dropped under the lock, or not at all"
    );
}

/// However the consumer leaves, a caller after it is refused instead of waiting on nobody.
#[test]
fn a_consumer_that_panics_closes_behind_it() {
    let slot: Arc<Closable<Option<u8>>> = Arc::default();
    let guard = CloseOnDrop::new(slot.clone());

    let consumer = std::thread::spawn(move || {
        let _guard = guard;
        panic!("the consumer died");
    });
    assert!(consumer.join().is_err());

    assert_eq!(slot.deposit(7, |waiting, n| waiting.replace(n)), Err(7));
    assert_eq!(slot.wait_for(Option::take), None);
}
