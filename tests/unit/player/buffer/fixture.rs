//! The parked reader that the tests of `src/player/buffer/` share, attached once to its `mod.rs` by
//! `#[path]`.

use super::{RamBuffer, RamBufferWriter, ReadStop};

/// A decoder's buffer with nothing landed, a reader of it parked in a thread.
pub(super) fn parked() -> (
    RamBuffer,
    RamBufferWriter,
    std::sync::mpsc::Receiver<Option<ReadStop>>,
    std::sync::Arc<std::sync::atomic::AtomicBool>,
) {
    let (buffer, writer) = RamBuffer::new_for_test(1024);
    let cancel = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut reader = buffer.clone().with_reader_cancel(cancel.clone());
    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = std::io::Read::read(&mut reader, &mut [0; 8]);
        let _ = tx.send(read.err().and_then(|e| ReadStop::from_io(&e)));
    });
    while !buffer.is_stalled() {
        std::thread::yield_now();
    }
    (buffer, writer, rx, cancel)
}
