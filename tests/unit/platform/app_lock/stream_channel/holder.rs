//! Tests for `src/platform/app_lock/stream_channel/holder.rs`, attached to it by `#[path]`.

use super::*;
use crate::platform::app_lock::stream_channel::bounded::connect_by;
use crate::platform::app_lock::stream_channel::tests::{in_a_second, wiring};

/// The holder takes the message of a launch that gave up on its answer and left.
#[test]
fn a_frame_whose_sender_left_is_taken() {
    let dir = tempfile::tempdir().expect("a directory");
    let path = dir.path().join("f.sock");
    let listener = UnixListener::bind(&path).expect("a listener");
    let mut client = connect_by(&path, in_a_second()).expect("connected");
    client.write_by(&[TAG_FOCUS], in_a_second()).expect("sent");
    drop(client);
    let (stream, _) = listener.accept().expect("accepted");
    let (wiring, received) = wiring();
    let closer = Closer {
        closing: AtomicBool::new(false),
        gate: Mutex::new(()),
    };

    answer(stream, own_uid(), &closer, wiring.peer, &wiring.out);
    assert_eq!(
        received.try_recv().expect("the frame was lost"),
        FOCUS_SIGNAL.as_bytes()
    );
}
