//! Tests for `src/player/cache/queue.rs`, attached to it by `#[path]`.

use std::sync::{Arc, Mutex};

use super::{Change, ChangeQueue, Completion, Entry, Pending, Pushed, Unanswered};
use crate::util::closable::CloseOnDrop;

type Heard = Arc<Mutex<Vec<Result<(), Unanswered>>>>;

/// Each completion reports here whether it answered with a state, or why it did not.
fn recorder() -> (Heard, impl Fn() -> Completion) {
    let heard = Heard::default();
    let sink = heard.clone();
    let make = move || {
        let sink = sink.clone();
        Completion::new(move |outcome| sink.lock().unwrap().push(outcome.map(|_| ())))
    };
    (heard, make)
}

fn switch(enabled: bool, completion: Option<Completion>) -> Change {
    Change::Switch {
        enabled,
        completion,
    }
}

fn resize(max_bytes: u64, completion: Option<Completion>) -> Change {
    Change::Resize {
        max_bytes,
        completion,
    }
}

fn shape(pending: &Pending) -> Vec<String> {
    pending
        .entries
        .iter()
        .map(|entry| match entry {
            Entry::Switch {
                enabled,
                completion,
            } => format!("switch {enabled} x{}", usize::from(completion.is_some())),
            Entry::Wipe => "clear".into(),
            Entry::Resize {
                max_bytes,
                completion,
            } => format!("cap {max_bytes} x{}", usize::from(completion.is_some())),
        })
        .collect()
}

#[test]
fn no_more_than_five_changes_wait() {
    let mut pending = Pending::default();
    for round in 0..1000u64 {
        for change in [
            switch(round % 2 == 0, None),
            Change::Wipe,
            switch(true, None),
            resize(round, None),
        ] {
            assert!(matches!(pending.push(change), Pushed::Queued));
            assert!(pending.entries.len() <= 5, "round {round}");
        }
    }
    assert_eq!(
        shape(&pending),
        [
            "switch true x0",
            "clear",
            "switch true x0",
            "cap 999 x0",
            "switch true x0"
        ]
    );
}

/// The page's click would otherwise hang on an answer nobody sends.
#[test]
fn a_closed_queue_fails_what_waits_and_what_comes() {
    let (heard, completion) = recorder();
    let queue = ChangeQueue::default();
    queue.push(switch(true, Some(completion())));
    queue.push(Change::Wipe);
    queue.push(switch(false, Some(completion())));

    drop(CloseOnDrop::new(&queue.0));
    let not_applied = Err(Unanswered::NotApplied);
    assert_eq!(*heard.lock().unwrap(), [not_applied; 2], "the waiting ones");

    queue.push(resize(1, Some(completion())));
    assert_eq!(*heard.lock().unwrap(), [not_applied; 3], "the one after");
    assert!(
        matches!(
            queue.0.deposit(Change::Wipe, Pending::push),
            Err(Change::Wipe)
        ),
        "a Clear asks no answer"
    );
}
