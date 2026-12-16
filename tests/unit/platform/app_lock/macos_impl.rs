//! Tests for `src/platform/app_lock/macos_impl.rs`, attached to it by `#[path]`.

use std::io::{Read, Write};
use std::sync::{Mutex, mpsc};

use super::*;

/// A peer of this account is let in by what the kernel reports, not by a stand-in: a failing
/// `getpeereid` would turn every link away with only a gated line in the log. No test names a
/// foreign peer, which one account cannot produce.
#[test]
fn a_same_account_peer_is_acknowledged_by_the_real_getpeereid() {
    let data = tempfile::tempdir().expect("a data directory");
    let (sender, received) = mpsc::channel();
    let sender = Mutex::new(sender);
    let wiring = Wiring {
        peer: peer_uid,
        out: Arc::new(move |bytes: &[u8]| {
            let _ = sender
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .send(bytes.to_vec());
        }),
    };
    let acquired =
        stream_channel::acquire_in(data.path(), None, &wiring, None, |_| stream_channel::Late {
            read: stream_channel::Drained::NoLink,
            unread: 0,
        });
    let Acquired::Running {
        guard: Some(_guard),
        ..
    } = acquired
    else {
        panic!("the first launch did not hold the lock");
    };

    let path = channel_paths(data.path()).remove(0);
    let mut client = UnixStream::connect(path).expect("the holder listens");
    client.write_all(b"F").expect("the focus request goes");
    let mut answer = [0u8; 1];
    client.read_exact(&mut answer).expect("the holder answers");
    assert_eq!(
        answer,
        [1],
        "the holder turned a peer of its own account away"
    );
    assert_eq!(
        received
            .recv_timeout(crate::state::HANG_GUARD)
            .expect("the request reached the running instance"),
        b"focus"
    );
}
