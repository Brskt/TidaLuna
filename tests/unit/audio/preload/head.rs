//! Tests for `src/audio/preload/head.rs`, attached to it by `#[path]`.

use super::HEAD_TARGET_BYTES;
use crate::audio::bandwidth::GovernorHandle;
use crate::audio::preload::tests::PRELOAD_TESTS;
use crate::player::buffer::{DownloadFailure, DownloadOwner};
use tokio_util::sync::CancellationToken;

/// The load path's own head guard, and why it waits instead of refusing.
///
/// `peek_data` holds a fade back from a buffer whose head has not landed. The load path is the
/// other consumer of the same slot and had no guard at all: it handed the buffer straight to
/// the player thread, which probes it with a BLOCKING read and parks there for up to thirty
/// seconds (no time updates, no seek, no pause) for a load arriving in the window between a
/// download being published and its first bytes arriving.
///
/// Refusing would have been the wrong shape: it sends the load to open a SECOND download of
/// bytes already on their way, which is what publishing early exists to prevent. The record is
/// still taken the instant it matches; only the handover to the player thread waits.
#[tokio::test]
async fn a_load_waits_for_the_head_before_the_player_thread_sees_the_buffer() {
    let _serialised = PRELOAD_TESTS.lock().await;
    let (buffer, writer) = crate::player::buffer::RamBuffer::new(
        1_000_000,
        DownloadOwner::Preload,
        CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );

    // A load nobody is waiting for any more stops at once rather than spending the deadline.
    let gave_up_at = std::time::Instant::now();
    assert!(
        !crate::audio::preload::head_has_landed(&buffer, || false).await,
        "a superseded load must not wait for a head it will never use"
    );
    assert!(
        gave_up_at.elapsed() < std::time::Duration::from_millis(500),
        "the wait ran on after its caller had gone"
    );

    // The head lands while the load is waiting: the wait is what makes the buffer probeable.
    let feeder = tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(80)).await;
        writer.write_counted(&vec![0u8; HEAD_TARGET_BYTES as usize]);
    });
    assert!(
        crate::audio::preload::head_has_landed(&buffer, || true).await,
        "the head arrived, so the load must proceed with the copy it adopted"
    );
    assert!(
        buffer.written() >= HEAD_TARGET_BYTES,
        "the load was let through on a buffer the player thread would have blocked on"
    );
    feeder.await.unwrap();
}

/// A wait for the head ends when no further byte can arrive, whatever ended the download.
///
/// All three causes below leave `written` short of the target for good, and the wait used to
/// consult neither of the flags that say so: it spent the whole `HEAD_WAIT_TIMEOUT_MS` on
/// each of them before falling back to the ordinary load. That is eight seconds of silence
/// between two tracks, with the outgoing one already stopped.
///
/// One test for the three because they are one behaviour asked of three states: a failure
/// and a clean end both latch `finished`, while a writer dropped mid-flight latches
/// `cancelled` instead, and a wait that reads only one of the two answers half the class.
#[tokio::test]
async fn a_terminal_download_stops_the_head_wait_however_it_ended() {
    let short = (HEAD_TARGET_BYTES / 4) as usize;
    let new_buffer = || {
        crate::player::buffer::RamBuffer::new(
            1_000_000,
            DownloadOwner::Preload,
            CancellationToken::new(),
            GovernorHandle::ungoverned(),
        )
    };

    let (failed, writer) = new_buffer();
    writer.write_counted(&vec![0u8; short]);
    writer.finish_with_error(DownloadFailure::Network, "connection gone".to_string());
    let waited = std::time::Instant::now();
    assert!(
        !crate::audio::preload::head_has_landed(&failed, || true).await,
        "a download that died cannot deliver the head it is being waited on for"
    );
    assert!(
        waited.elapsed() < std::time::Duration::from_millis(500),
        "the wait sat out its deadline on a buffer whose failure was already known"
    );

    // A body that ends cleanly under its announced length announces nothing at all: no error
    // is set, and `written` simply stops. Only `finished` tells the waiter it is over.
    let (short_body, writer) = new_buffer();
    writer.write_counted(&vec![0u8; short]);
    writer.finish();
    let waited = std::time::Instant::now();
    assert!(
        !crate::audio::preload::head_has_landed(&short_body, || true).await,
        "a body that ended short of the head target will not grow past it"
    );
    assert!(
        waited.elapsed() < std::time::Duration::from_millis(500),
        "a clean end left the wait believing bytes were still coming"
    );

    let (abandoned, writer) = new_buffer();
    writer.write_counted(&vec![0u8; short]);
    drop(writer);
    let waited = std::time::Instant::now();
    assert!(
        !crate::audio::preload::head_has_landed(&abandoned, || true).await,
        "the writer is gone, so the head can no longer arrive"
    );
    assert!(
        waited.elapsed() < std::time::Duration::from_millis(500),
        "a dropped writer left the wait parked on a producer that no longer exists"
    );
}

/// The head landing and the download ending are not exclusive, and the order the two are
/// read in decides whether a good buffer is refused.
///
/// A writer that lands its last chunk and then ends leaves both true at once. Bytes have to
/// win: the caller asked whether the head is probeable, and it is. This pins the answer
/// against a wait that would ask "is it over?" first and refuse a head already in hand.
#[tokio::test]
async fn a_head_that_lands_as_its_download_ends_is_still_a_hit() {
    let (buffer, writer) = crate::player::buffer::RamBuffer::new(
        HEAD_TARGET_BYTES,
        DownloadOwner::Preload,
        CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );
    writer.write_counted(&vec![0u8; HEAD_TARGET_BYTES as usize]);
    writer.finish();

    assert!(
        crate::audio::preload::head_has_landed(&buffer, || true).await,
        "the head is there to be probed, so the end of the download is not a refusal"
    );
}
