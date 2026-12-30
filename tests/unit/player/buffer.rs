//! Tests for `src/player/buffer.rs`, attached to it by `#[path]`.

use super::*;
use std::io::{Read, Seek};

/// A reader starved at the download frontier parks inside `read`, where it answers no command.
/// Whoever joins that thread waits with it; retiring the reader has to end the wait on the
/// signal rather than on the read's own 5s timeout, which is the margin measured here.
#[test]
fn a_retired_reader_stops_waiting_on_the_signal_not_the_timeout() {
    // Held for the test: dropping the writer cancels the whole buffer, which would end the
    // wait for a different reason than the one under test.
    let (buffer, _writer) = RamBuffer::new_for_test(1024);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut reader = buffer.clone().with_reader_cancel(cancel.clone());

    let reading = std::thread::spawn(move || {
        let mut sink = [0u8; 64];
        reader.read(&mut sink)
    });

    // Let it reach the wait first: signalling before the read starts proves nothing about
    // waking a parked reader.
    std::thread::sleep(std::time::Duration::from_millis(50));
    let signalled_at = std::time::Instant::now();
    cancel.store(true, Relaxed);
    buffer.wake_readers();
    let outcome = reading.join().expect("the reader thread must not panic");
    let waited = signalled_at.elapsed();

    let err = outcome.expect_err("a retired reader reports instead of returning bytes");
    assert_eq!(
        err.kind(),
        std::io::ErrorKind::Other,
        "never Interrupted: symphonia's read_buf_exact retries that kind forever"
    );
    assert!(
        waited < std::time::Duration::from_secs(2),
        "woke on its own timeout rather than on the signal: waited {waited:?}"
    );
}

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

/// Retirement is per-reader, which is what a device switch relies on when it respawns a
/// decoder on the same bytes. Cancelling the buffer instead would take those bytes with it.
#[test]
fn retiring_one_reader_leaves_the_buffer_readable_by_the_next() {
    let (buffer, writer) = RamBuffer::new_for_test(4);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut retired = buffer.clone().with_reader_cancel(cancel.clone());
    cancel.store(true, Relaxed);

    let _ = writer.write_counted(b"data");
    writer.finish();

    // The retired reader meets its own flag on its next read, and the buffer stays whole.
    let mut one = [0u8; 1];
    assert!(
        retired.read(&mut one).is_err(),
        "the retired reader read on"
    );

    let mut fresh = buffer.clone();
    let mut sink = [0u8; 4];
    fresh
        .read_exact(&mut sink)
        .expect("a reader taken after the retirement reads the bytes normally");
    assert_eq!(&sink, b"data");
    assert!(
        buffer.is_reusable(),
        "a retired reader must not mark the buffer itself unusable"
    );
    drop(retired);
}

/// The arm site itself, which also asks the governor pacing this download to hurry.
#[test]
fn a_read_far_past_the_frontier_arms_a_range_restart() {
    let governor = GovernorHandle::ungoverned();
    let (buffer, writer) = RamBuffer::new(
        1024 * 1024,
        DownloadOwner::Playback,
        CancellationToken::new(),
        governor.clone(),
    );
    let _ = writer.write_counted(&[0u8; 1024]);
    let mut reader = buffer.clone();
    // Past the written frontier by more than the lookahead the buffer waits through: the
    // read asks for a restart instead of sitting on the download catching up.
    reader
        .seek(std::io::SeekFrom::Start(1024 + 64 * 1024))
        .expect("seeking a RamBuffer moves its cursor and nothing else");

    let reading = std::thread::spawn(move || {
        let mut sink = [0u8; 64];
        reader.read(&mut sink)
    });
    // The request is posted before the wait begins.
    std::thread::sleep(std::time::Duration::from_millis(50));

    assert!(
        writer.has_restart_pending(),
        "a cursor past the lookahead has to move the download, not wait for it"
    );
    assert!(
        governor.buffer_progress().seek_boost_pending(),
        "the boost goes to the governor pacing this buffer's download"
    );

    // Release the parked reader, then insist on how it ended: a discarded join would hide a
    // panic on that thread behind assertions that pass anyway.
    buffer.cancel();
    let outcome = reading.join().expect("the reading thread must not panic");
    assert_eq!(
        outcome
            .expect_err("the cancel above ends the parked read")
            .kind(),
        std::io::ErrorKind::Other,
        "never Interrupted: symphonia's read_buf_exact retries that kind forever"
    );
}

/// Three ways a read can fail, three answers the decoder owes, three kinds.
///
/// A dead network raises the no-connection banner and holds the queue. A deliberate stop says
/// nothing, someone having asked for it. An unusable source reports a media error and lets the
/// queue advance, the opposite of the network's answer, and the reason the two cannot share a
/// kind.
///
/// The writer's retry budget (eight reconnects, about fourteen seconds) runs out well before
/// the reader's thirty, so on a pulled cable it is ALWAYS `finish_with_error` that speaks,
/// never the read timeout. Listening only for the timeout, a cut network reached the listener
/// as "unexpected error (NPO03)". The correction swept the other way: `finish_with_error`
/// gives up for six reasons and only two are the network, so an expired url's 403 and a key
/// that will not decrypt both announced "no internet" over a healthy connection.
///
/// None of the three may be `Interrupted`: symphonia's `read_buf_exact` retries it without
/// limit, and with the stop flags latched a decode thread spins at full CPU inside
/// `next_packet` while `cancel_crossfade` waits on its join for good.
#[test]
fn the_three_ways_a_read_fails_report_three_kinds() {
    let mut sink = [0u8; 16];

    let (failed, writer) = RamBuffer::new_for_test(1024);
    writer.finish_with_error(
        DownloadFailure::Network,
        "network error after 8 reconnects".to_string(),
    );
    let network = failed
        .clone()
        .read(&mut sink)
        .expect_err("a failed download cannot read")
        .kind();

    let (unreadable, writer3) = RamBuffer::new_for_test(1024);
    writer3.finish_with_error(
        DownloadFailure::Source,
        "range request status: 403".to_string(),
    );
    let source = unreadable
        .clone()
        .read(&mut sink)
        .expect_err("a failed download cannot read")
        .kind();

    let (cancelled, _writer2) = RamBuffer::new_for_test(1024);
    cancelled.cancel();
    let stopped = cancelled
        .clone()
        .read(&mut sink)
        .expect_err("a cancelled buffer cannot read")
        .kind();

    assert_ne!(
        network, stopped,
        "the decoder cannot tell a dead network from a stop it was asked for"
    );
    assert_ne!(
        network, source,
        "a rejected status announces no internet over a healthy connection"
    );
    assert_ne!(
        source, stopped,
        "an unusable source has to be announced, unlike a stop"
    );
    assert_eq!(network, std::io::ErrorKind::ConnectionAborted);
    assert_eq!(source, std::io::ErrorKind::InvalidData);
    for kind in [network, source, stopped] {
        assert_ne!(
            kind,
            std::io::ErrorKind::Interrupted,
            "never Interrupted: symphonia's read_buf_exact retries that kind forever"
        );
    }
}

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

/// A read at or a few KB past the head's end, while a restart has the stream elsewhere, brings the
/// stream back to the head's end: a window there leaves a hole nothing refills, and the track
/// never reaches the disk cache.
#[test]
fn a_read_at_or_just_past_the_heads_end_restarts_there_while_a_window_is_elsewhere() {
    for cursor in [1024, 1024 + 8 * 1024] {
        let (buffer, writer) = RamBuffer::new_for_test(1024 * 1024);
        writer.write_counted(&[1u8; 1024]);
        writer.reset_for_range(512 * 1024);
        writer.write_counted(&[3u8; 1024]);

        let mut reader = buffer.clone();
        reader
            .seek(std::io::SeekFrom::Start(cursor))
            .expect("seeking a RamBuffer moves its cursor and nothing else");
        let reading = std::thread::spawn(move || {
            let mut sink = [0u8; 64];
            reader.read(&mut sink)
        });
        // The request is posted before the wait begins.
        std::thread::sleep(std::time::Duration::from_millis(50));

        assert_eq!(
            writer.take_restart_target(),
            Some(1024),
            "a read at {cursor} left the head a hole it can never fill"
        );

        buffer.cancel();
        let outcome = reading.join().expect("the reading thread must not panic");
        assert!(outcome.is_err(), "a cancelled buffer serves no read");
    }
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

/// A download can die with audio still held, on a 404 for one: it is played before the failure
/// speaks.
#[test]
fn a_dead_download_serves_what_it_holds_before_it_fails() {
    let (mut buffer, writer) = RamBuffer::new_for_test(1024);
    writer.write_counted(&[7u8; 100]);
    writer.finish_with_error(DownloadFailure::Network, "gone".to_string());
    let mut sink = [0u8; 64];

    assert_eq!(buffer.read(&mut sink).expect("held bytes"), 64);
    assert_eq!(buffer.read(&mut sink).expect("held bytes"), 36);
    let failed = buffer.read(&mut sink).expect_err("past the held bytes");
    assert_eq!(failed.kind(), std::io::ErrorKind::ConnectionAborted);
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

/// A decoder's buffer with nothing landed, a reader of it parked in a thread.
fn parked() -> (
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

/// A seek never reaches a decoder's probe: cut short, that fails the track for good.
#[test]
fn a_seek_leaves_a_probing_decoder_parked() {
    let (buffer, _writer, read, cancel) = parked();
    buffer.interrupt_for_seek(1);
    let cut = read.recv_timeout(std::time::Duration::from_millis(200));
    cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    buffer.wake_readers();
    assert!(cut.is_err(), "the probe was cut short");
}

/// A parked reader looks again every 5 s. Asking again for the restart under way would drop that
/// request each time, and a silent host would never count as lost.
#[test]
fn a_restart_under_way_is_not_asked_for_again() {
    let (buffer, writer) = RamBuffer::new_for_test(10_000_000);
    let mut reader = buffer.clone();
    reader.seek(std::io::SeekFrom::Start(9_000_000)).unwrap();
    let reads = std::thread::spawn(move || reader.read(&mut [0; 8]).is_err());
    while !buffer.is_stalled() {
        std::thread::yield_now();
    }
    assert_eq!(writer.take_restart_target(), Some(9_000_000));
    buffer.wake_readers();
    let again = std::time::Instant::now();
    while again.elapsed().as_millis() < 100 {
        assert_eq!(writer.take_restart_target(), None);
    }
    buffer.cancel();
    assert!(reads.join().unwrap());
}

/// A read of a hole cut by a seek leaves the end of the file known: cleared with no restart asked
/// for, the track would hang at its end.
#[test]
fn a_read_cut_in_a_hole_leaves_the_end_known() {
    let (buffer, writer) = RamBuffer::new_for_test(100);
    writer.write_counted(&[1; 10]);
    writer.reset_for_range(50);
    writer.write_counted(&[5; 50]);
    writer.finish();
    let mut reader = buffer.with_reader_cancel(Default::default());
    reader.start_demuxing();
    reader.interrupt_for_seek(1);
    reader.seek(std::io::SeekFrom::Start(20)).unwrap();
    let cut = reader.read(&mut [0; 4]).unwrap_err();
    assert_eq!(ReadStop::from_io(&cut), Some(ReadStop::SeekPending));

    reader.seek_taken(1);
    reader.seek(std::io::SeekFrom::Start(90)).unwrap();
    assert_eq!(reader.read(&mut [0; 20]).unwrap(), 10);
    assert_eq!(reader.read(&mut [0; 4]).unwrap(), 0);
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
