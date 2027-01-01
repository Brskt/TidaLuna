//! Tests for `src/platform/app_lock/stream_channel/bounded.rs`, attached to it by `#[path]`.

use std::os::unix::net::UnixListener;
use std::sync::mpsc;

use super::*;
use crate::platform::app_lock::stream_channel::tests::in_a_second;
use crate::platform::app_lock::stream_channel::{ACK_CLOSING, TAG_FOCUS};

/// A holder that accepts nothing fills its queue, and a plain connect then waits on it for ever
/// on Linux. The bounded one gives up at its deadline, with an error (macOS refuses at once).
#[test]
fn a_connect_to_a_full_queue_gives_up_at_its_deadline() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("q.sock");
    let listener = UnixListener::bind(&path).expect("a listener that never accepts");
    // SAFETY: `listen` again on a descriptor the listener keeps open, to shrink its queue.
    assert_eq!(unsafe { libc::listen(listener.as_raw_fd(), 1) }, 0);
    let wait = Duration::from_millis(100);
    let mut queued = Vec::new();
    loop {
        let began = Instant::now();
        match connect_by(&path, began + wait) {
            Ok(stream) => queued.push(stream),
            Err(_) => {
                assert!(
                    began.elapsed() < wait * 20,
                    "the connect outlived its deadline"
                );
                break;
            }
        }
        assert!(queued.len() < 2000, "the queue never filled");
    }
    assert!(!queued.is_empty(), "no connection ever queued");
}

/// A holder on its way out answers and closes at once. A launch that misses that answer exits
/// instead of waiting for the lock, and its link is lost.
#[test]
fn a_holder_that_answered_and_left_is_still_heard() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("h.sock");
    let listener = UnixListener::bind(&path).expect("a listener");
    let mut client = connect_by(&path, in_a_second()).expect("connected");
    let (mut held, _) = listener.accept().expect("accepted");
    client.write_by(&[TAG_FOCUS], in_a_second()).expect("sent");
    let mut tag = [0u8; 1];
    held.read_exact(&mut tag).expect("the holder read it");
    held.write_all(&[ACK_CLOSING]).expect("the holder answered");
    drop(held);

    let mut ack = [0u8; 1];
    client
        .read_by(&mut ack, in_a_second())
        .expect("the answer was lost");
    assert_eq!(ack[0], ACK_CLOSING);
}

/// The deadline is already past when the read starts. A blocking stream would wait on a silent
/// client for as long as that client stays connected, and hold every later launch behind it.
#[test]
fn a_silent_client_cannot_outlast_the_deadline() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("s.sock");
    let listener = UnixListener::bind(&path).expect("a listener");
    let _client = connect_by(&path, in_a_second()).expect("connected");
    let (stream, _) = listener.accept().expect("accepted");
    let (done, finished) = mpsc::channel();
    std::thread::spawn(move || {
        let mut stream = Bounded::accepted(stream).expect("a bounded stream");
        let _ = done.send(stream.read_by(&mut [0], Instant::now()));
    });
    let read = finished
        .recv_timeout(crate::state::HANG_GUARD)
        .expect("the read outlasted its deadline");
    assert_eq!(
        read.expect_err("a silent client sent nothing").kind(),
        ErrorKind::TimedOut
    );
}
