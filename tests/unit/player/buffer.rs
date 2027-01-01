//! Tests for `src/player/buffer/mod.rs`, attached to it by `#[path]`.

use super::{DownloadFailure, DownloadOwner, RamBuffer};
use crate::audio::bandwidth::GovernorHandle;

/// `cancel()` has no undo, and every read after it fails. A finished buffer that
/// was cancelled reads no better than an empty one: the case this predicate promises
/// its callers it has ruled out, and the one a failed load leaves sitting in `current_buffer`.
#[test]
fn a_cancelled_buffer_is_not_reusable_even_once_complete() {
    let (buffer, writer) = RamBuffer::new_for_test(4);
    let _ = writer.write_counted(b"data");
    writer.finish();
    assert!(
        buffer.is_reusable(),
        "a complete buffer with its bytes present is the reusable case"
    );

    buffer.cancel();

    assert!(
        !buffer.is_reusable(),
        "a decoder handed this buffer would fail on its first read"
    );
}

/// A staged track is published while it is still filling, and becoming current is a fact
/// about the BUFFER. The download's two decisions (which bucket pays, which url a
/// reconnect uses) are read from it per chunk, and the handover reaches a task that was
/// spawned long before it. Held by value in that task, as it was, it could not change at
/// all: a hi-res track adopted from a preload stayed pinned to the fixed preload rate,
/// which sits below what it needs to play in real time.
#[test]
fn adoption_moves_a_staged_download_to_playback() {
    let (buffer, writer) = RamBuffer::new(
        1024,
        DownloadOwner::Preload,
        tokio_util::sync::CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );
    assert_eq!(
        writer.owner(),
        DownloadOwner::Preload,
        "it starts out staged ahead of the listener"
    );

    // What `commit_peeked` and `take_preloaded_if_match` do when the staged record is spent.
    buffer.adopt_as_playback();

    assert_eq!(
        writer.owner(),
        DownloadOwner::Playback,
        "the task filling it is told without being restarted"
    );
}

/// The token lives in the buffer so that handing the buffer over hands the download over
/// with it. Both adoption sites used to clear the only slot naming it, after which nothing
/// could stop that download at all.
#[test]
fn the_buffer_carries_the_token_that_stops_its_download() {
    let token = tokio_util::sync::CancellationToken::new();
    let (buffer, writer) = RamBuffer::new(
        1024,
        DownloadOwner::Preload,
        token.clone(),
        GovernorHandle::ungoverned(),
    );

    assert!(!writer.cancel_token().is_cancelled());
    buffer.cancel_download();

    assert!(
        writer.cancel_token().is_cancelled(),
        "a holder of the buffer alone can stop the task filling it"
    );
    assert!(
        token.is_cancelled(),
        "and the caller's own copy names the same download"
    );
}

/// `set_current_buffer` stops the download of the buffer it displaces, and the device
/// rebuild and the exclusive and ASIO respawns reinstall a CLONE of the one already
/// current. Telling those apart is what keeps a rebuild from killing the download of the
/// track still playing.
#[test]
fn a_clone_is_not_a_different_stream() {
    let (first, _writer) = RamBuffer::new_for_test(1024);
    let (second, _writer2) = RamBuffer::new_for_test(1024);

    assert!(first.is_same_stream(&first.clone()));
    assert!(
        !first.is_same_stream(&second),
        "same size, different download"
    );
}

/// The truncation invariant the two extents could break: a hole, then a window that runs to the
/// end, holds `total_len` bytes' worth of reads and is still not the file.
#[test]
fn a_hole_before_a_window_that_reaches_the_end_is_not_a_whole_file() {
    let (buffer, writer) = RamBuffer::new_for_test(100);
    writer.write_counted(&[1u8; 40]);
    writer.reset_for_range(70);
    writer.write_counted(&[3u8; 30]);
    writer.set_ciphertext(
        tempfile::NamedTempFile::new().expect("a temp file for the staged ciphertext"),
        70,
    );
    writer.finish();

    assert!(
        !buffer.is_complete(),
        "bytes 40..70 never arrived, whatever reached the end"
    );
    assert!(
        buffer.take_ciphertext().is_none(),
        "a file with a hole handed over is a corrupt track indexed as whole"
    );
}

/// A body that ends under its announced length is NOT a complete file, and everything that
/// keeps these bytes has to be told so.
///
/// `finish()` says the stream ended, not that the file arrived: an HTTP/2 `RST_STREAM` with
/// `NO_ERROR` mid-body, and a reconnect answered `416`, both end a short transfer with no
/// error set at all. Reading `finished` alone, the three consumers here each keep a truncated
/// track: two hand it to the disk cache, where it is indexed as whole and served as valid on
/// every later play, and the third replays it from RAM after a device switch.
#[test]
fn a_body_that_ends_under_its_announced_length_is_not_a_whole_file() {
    let (short, writer) = RamBuffer::new_for_test(4096);
    writer.write_counted(&[1u8; 1024]);
    writer.set_ciphertext(
        tempfile::NamedTempFile::new().expect("a temp file for the staged ciphertext"),
        1024,
    );
    writer.finish();

    assert!(
        !short.is_complete(),
        "1 KB of an announced 4 KB is not the entire file, whatever `finished` says"
    );
    assert!(
        short.take_ciphertext().is_none(),
        "a truncated ciphertext handed over is a truncated track indexed as whole"
    );
    assert!(
        !short.is_reusable(),
        "reusing it replays the truncation instead of rebuilding from the source"
    );

    // The whole body, same announced length: the answer every healthy download gets, and the
    // one a length comparison must not cost.
    let (whole, writer) = RamBuffer::new_for_test(4096);
    writer.write_counted(&[1u8; 4096]);
    writer.set_ciphertext(
        tempfile::NamedTempFile::new().expect("a temp file for the staged ciphertext"),
        4096,
    );
    writer.finish();

    assert!(whole.is_complete(), "the announced length arrived in full");
    assert!(
        whole.take_ciphertext().is_some(),
        "a complete download is what the disk cache exists to keep"
    );
    assert!(
        whole.is_reusable(),
        "a complete buffer still in memory is what a device switch reuses"
    );
}

/// A decoder rejected the bytes while the download was still arriving: completing it later must
/// not put them in the disk cache.
#[test]
fn barred_bytes_never_reach_the_cache() {
    let (buffer, writer) = RamBuffer::new_for_test(4);
    buffer.bar_from_cache();
    writer.write_counted(&[1u8; 4]);
    writer.set_ciphertext(tempfile::NamedTempFile::new().expect("a temp file"), 4);
    writer.finish();

    assert!(buffer.is_complete());
    assert!(buffer.take_ciphertext().is_none());
}

/// A head still arriving is the track: another output starts on it with no new load. A download
/// that failed is not, and takes one.
#[test]
fn a_held_head_is_reusable_while_its_download_stands() {
    let (buffer, writer) = RamBuffer::new_for_test(1_000);
    let _ = writer.write_counted(b"head");
    assert!(buffer.is_reusable());
    // Failed while filling a far window: the head stands, the rest cannot come.
    writer.reset_for_range(500);
    writer.finish_with_error(DownloadFailure::Source, "refused".into());
    assert!(!buffer.is_reusable());
}
