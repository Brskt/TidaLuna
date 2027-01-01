//! Tests for `src/player/buffer/write.rs`, attached to it by `#[path]`.

use super::Waiter;
use crate::player::buffer::RamBuffer;
use crate::player::buffer::fixture::parked;
use std::io::Read;
use std::sync::Arc;

/// A seek near the start probes past the frontier, then comes back into the head. The restart that
/// probe armed must keep the head, or the track never reaches the disk cache; a stream back from
/// the head's end then completes it.
#[test]
fn a_restart_ahead_keeps_the_head_and_a_return_to_its_end_makes_the_file_whole() {
    let (buffer, writer) = RamBuffer::new_for_test(100);
    writer.write_counted(&[1u8; 40]);
    assert!(
        !writer.reset_for_range(70),
        "a stream opened past the head does not continue it"
    );
    writer.write_counted(&[3u8; 30]);

    let mut reader = buffer.clone();
    let mut head = [0u8; 40];
    reader
        .read_exact(&mut head)
        .expect("the head is still in memory after a restart ahead of it");
    assert_eq!(head, [1u8; 40]);

    assert!(
        writer.reset_for_range(40),
        "a stream from the head's end continues it"
    );
    writer.write_counted(&[2u8; 60]);
    writer.set_ciphertext(
        tempfile::NamedTempFile::new().expect("a temp file for the staged ciphertext"),
        100,
    );
    writer.finish();

    assert!(buffer.is_complete(), "every byte from 0 arrived in order");
    assert!(
        buffer.take_ciphertext().is_some(),
        "a track the listener seeked once near its start never reached the disk cache"
    );
}

/// Who a download waits for: a listener who is playing and whose decoder is dry.
#[test]
fn only_a_playing_decoder_is_a_listener() {
    let (buffer, writer, _read, cancel) = parked();
    let progress = writer.governor().buffer_progress().clone();
    assert_eq!(writer.waiter(), Waiter::Nobody, "paused");
    progress.set_playback_active(true);
    assert_eq!(writer.waiter(), Waiter::Listener);
    let cast = crate::player::OriginCell::new(crate::player::LoadOrigin::Connect);
    buffer.follow_owner(Arc::new(cast));
    assert_eq!(writer.waiter(), Waiter::Loader, "a cast");
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    buffer.wake_readers();
}

/// A probe on the control thread is a load: it has to be able to fail.
#[test]
fn a_probe_is_no_listener() {
    let (buffer, writer) = RamBuffer::new_for_test(1024);
    let progress = writer.governor().buffer_progress().clone();
    progress.set_playback_active(true);
    let mut reader = buffer.clone();
    let parked = std::thread::spawn(move || std::io::Read::read(&mut reader, &mut [0; 8]));
    while !buffer.is_stalled() {
        std::thread::yield_now();
    }
    assert_eq!(writer.waiter(), Waiter::Loader);
    buffer.cancel();
    let _ = parked.join();
}

/// A download that ended is asking no more, whatever it met on the way: a reader of a hole would
/// wait for ever.
#[test]
fn a_download_that_ends_stops_retrying() {
    let (buffer, writer) = RamBuffer::new_for_test(1_000);
    let reader = buffer.with_reader_cancel(Default::default());
    writer.set_retrying(true);
    assert!(reader.lost_host());
    writer.finish();
    assert!(!reader.lost_host());
}
