//! Tests for `src/player/buffer/read.rs`, attached to it by `#[path]`.

use crate::audio::bandwidth::GovernorHandle;
use crate::player::buffer::fixture::parked;
use crate::player::buffer::{DownloadFailure, DownloadOwner, RamBuffer, ReadStop};
use std::io::{Read, Seek};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use tokio_util::sync::CancellationToken;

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
