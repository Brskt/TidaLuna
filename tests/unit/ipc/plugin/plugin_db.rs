//! Tests for `src/ipc/plugin/plugin_db.rs`, attached to it by `#[path]`.

use std::sync::{Arc, Mutex};

use super::Reply;

/// What a reply sent its sink: the answer, or the failure code.
type Heard = Arc<Mutex<Vec<Result<String, i32>>>>;

fn sink() -> (Heard, Reply) {
    let heard = Arc::new(Mutex::new(Vec::new()));
    let into = heard.clone();
    let reply = Reply::new(move |outcome| {
        into.lock().unwrap().push(outcome.map_err(|(code, _)| code));
    });
    (heard, reply)
}

/// An operation that never ran still settles the page's promise.
#[test]
fn a_dropped_reply_answers_503() {
    let (heard, reply) = sink();
    drop(reply);
    assert_eq!(*heard.lock().unwrap(), [Err(503)]);
}
