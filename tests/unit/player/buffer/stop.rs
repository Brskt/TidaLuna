//! Tests for `src/player/buffer/stop.rs`, attached to it by `#[path]`.

use super::{DownloadFailure, ReadStop};
use crate::player::buffer::RamBuffer;
use std::io::Read;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;

/// Which stop it was has to survive the trip through `io::Error`, because the kind cannot say:
/// `Other` is shared with symphonia, which mints its own inside the Vorbis bit reader. Read back
/// off the payload, the site that knew why is the site that says so, and a real failure must
/// not read back as a stop, since the answers the two owe the queue are opposite.
#[test]
fn a_stop_carries_which_stop_it_was() {
    let mut sink = [0u8; 16];

    let (cancelled, _writer) = RamBuffer::new_for_test(1024);
    cancelled.cancel();
    let err = cancelled
        .clone()
        .read(&mut sink)
        .expect_err("a cancelled buffer cannot read");
    assert_eq!(ReadStop::from_io(&err), Some(ReadStop::StreamCancelled));

    let (buffer, _writer2) = RamBuffer::new_for_test(1024);
    let retired = Arc::new(AtomicBool::new(true));
    let err = buffer
        .with_reader_cancel(retired)
        .read(&mut sink)
        .expect_err("a retired reader cannot read");
    assert_eq!(ReadStop::from_io(&err), Some(ReadStop::ReaderRetired));

    let (failed, writer3) = RamBuffer::new_for_test(1024);
    writer3.finish_with_error(
        DownloadFailure::Network,
        "network error after 8 reconnects".to_string(),
    );
    let err = failed
        .clone()
        .read(&mut sink)
        .expect_err("a failed download cannot read");
    assert_eq!(
        ReadStop::from_io(&err),
        None,
        "a dead network is not a stop anyone asked for"
    );
}
