//! Tests for `src/platform/app_lock/stream_channel.rs`, attached to it by `#[path]`.

use std::os::fd::AsRawFd;
use std::sync::mpsc;

use super::*;

fn own_peer(_: &UnixStream) -> std::io::Result<u32> {
    Ok(own_uid())
}

/// A wiring whose `Out` is a receiver of this test alone: nothing here touches the global
/// slot the running instance's links land in.
fn wiring() -> (Wiring, mpsc::Receiver<Vec<u8>>) {
    let (sender, received) = mpsc::channel();
    let sender = Mutex::new(sender);
    let out: Out = Arc::new(move |bytes: &[u8]| {
        let _ = sender
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .send(bytes.to_vec());
    });
    (
        Wiring {
            peer: own_peer,
            out,
        },
        received,
    )
}

fn late(read: Drained) -> Late {
    Late { read, unread: 0 }
}

/// The first launch of `data`: it holds the lock with its channel bound.
fn holder(data: &Path, extra: Option<PathBuf>, wiring: &Wiring) -> Guard {
    match acquire_in(data, extra, wiring, None, |_| late(Drained::NoLink)) {
        Acquired::Running {
            guard: Some(guard),
            unserved,
            late_link,
        } => {
            assert!(unserved.is_empty(), "the holder went without: {unserved:?}");
            assert!(late_link.is_none(), "a first launch read no launch event");
            guard.report_deaths();
            assert!(
                crate::logging::take_lines().is_empty(),
                "the reader of a fresh channel reported a death"
            );
            guard
        }
        Acquired::Running {
            guard: None,
            unserved,
            ..
        } => {
            panic!("the guard stood down: {unserved:?}")
        }
        Acquired::Left => panic!("the first launch found the lock taken"),
    }
}

fn in_a_second() -> Instant {
    Instant::now() + Duration::from_secs(5)
}

/// A crash releases the flock with the process and leaves the socket file where it was. The next
/// holder binds over it, and a launch reaches that one: a bind that tripped on the file would
/// leave a holder whose links go nowhere, with nothing said at the click.
#[test]
fn a_holder_that_left_a_socket_behind_is_replaced_by_the_next() {
    let data = tempfile::tempdir().expect("a data directory");
    let (first, _) = wiring();
    let stale = candidates(data.path(), None).remove(0);
    drop(holder(data.path(), None, &first));
    assert!(
        stale.exists(),
        "the dead holder's socket file is still there"
    );

    let (second, received) = wiring();
    let _guard = holder(data.path(), None, &second);
    let attempt = connect_and_send(
        &candidates(data.path(), None),
        Some("tidal://album/1"),
        in_a_second(),
    );
    assert_eq!(attempt.link, HandOff::Landed);
    assert_eq!(
        received
            .recv_timeout(crate::state::HANG_GUARD)
            .expect("the link reached the new holder"),
        b"tidal://album/1"
    );
}

/// The lock outlives the service by the whole teardown. A launch that came in during it was told
/// the holder is closing, and waits for the lock instead: it becomes the holder once the old one
/// is gone, with its link still to show.
#[test]
fn a_launch_that_finds_the_holder_closing_outwaits_it_and_takes_over() {
    let data = tempfile::tempdir().expect("a data directory");
    let (first_wiring, first_received) = wiring();
    let first = holder(data.path(), None, &first_wiring);
    first.closer.close();

    let (done, reached) = mpsc::channel();
    let data_path = data.path().to_owned();
    let (second_wiring, _) = wiring();
    let second = std::thread::spawn(move || {
        let launched = acquire_in(
            &data_path,
            None,
            &second_wiring,
            Some("tidal://album/1"),
            |_| panic!("read the launch events with a link on the command line"),
        );
        done.send(()).expect("the test is waiting");
        launched
    });

    assert!(
        reached.recv_timeout(Duration::from_millis(300)).is_err(),
        "the second launch left while the first still held the lock"
    );
    drop(first);
    reached
        .recv_timeout(crate::state::HANG_GUARD)
        .expect("the second launch never took over");
    assert!(
        matches!(
            second.join().expect("the second launch panicked"),
            Acquired::Running { guard: Some(_), .. }
        ),
        "the second launch gave its link up instead of holding the lock"
    );
    assert!(
        first_received.try_recv().is_err(),
        "the closing holder took a link it would never show"
    );
}

/// What `Landed` says: the bytes sent are the bytes the running instance received, and a link
/// too long for the channel never reaches it.
#[test]
fn a_link_that_lands_reaches_the_holder_as_sent() {
    let data = tempfile::tempdir().expect("a data directory");
    let (wiring, received) = wiring();
    let _guard = holder(data.path(), None, &wiring);
    let paths = candidates(data.path(), None);
    let take = || {
        received
            .recv_timeout(crate::state::HANG_GUARD)
            .expect("a message arrived")
    };

    let link = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
    assert_eq!(link.link, HandOff::Landed);
    assert_eq!(take(), b"tidal://album/1");

    let focus = connect_and_send(&paths, None, in_a_second());
    assert_eq!((focus.link, focus.focus), (HandOff::Landed, Focus::Asked));
    assert_eq!(take(), FOCUS_SIGNAL.as_bytes());

    let long = format!("tidal://{}", "a".repeat(MAX_LINK));
    let refused = connect_and_send(&paths, Some(&long), in_a_second());
    assert_eq!(
        (refused.link, refused.focus),
        (HandOff::TooLong, Focus::Asked)
    );
    assert_eq!(take(), FOCUS_SIGNAL.as_bytes(), "the link was sent anyway");
}

/// A path longer than a socket address can hold fails at `bind` and at `connect` alike. The holder
/// falls back to the next directory, and a client that has tried the first finds it there.
#[test]
fn a_socket_path_too_long_falls_back_to_the_next_candidate() {
    let base = tempfile::tempdir().expect("a base directory");
    let data = base.path().join("d".repeat(90));
    // Owner-only, like the system's per-user directory: a wider one is refused for the channel.
    let extra = tempfile::Builder::new()
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir()
        .expect("a short directory");
    let (wiring, received) = wiring();
    let _guard = holder(&data, Some(extra.path().to_owned()), &wiring);

    let paths = candidates(&data, Some(extra.path()));
    assert!(
        UnixStream::connect(&paths[0]).is_err(),
        "the first candidate was short enough to use"
    );
    let attempt = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
    assert_eq!(attempt.link, HandOff::Landed);
    assert_eq!(
        received
            .recv_timeout(crate::state::HANG_GUARD)
            .expect("the link reached the holder"),
        b"tidal://album/1"
    );
}

/// A launch whose command line carried no link may have been started for one: the system's
/// launch events are read once the lock is found taken, and what they carried goes to the
/// holder, or stays with this launch when it becomes the holder.
#[test]
fn a_link_read_late_by_the_loser_reaches_the_holder() {
    let data = tempfile::tempdir().expect("a data directory");
    let (wiring_a, received) = wiring();
    let _guard = holder(data.path(), None, &wiring_a);
    let left = acquire_in(data.path(), None, &wiring_a, None, |_| {
        late(Drained::Link("tidal://album/7".to_owned()))
    });
    assert!(matches!(left, Acquired::Left));
    assert_eq!(
        received
            .recv_timeout(crate::state::HANG_GUARD)
            .expect("the link reached the holder"),
        b"tidal://album/7"
    );

    // The same link read while the holder is leaving is the loser's to show.
    let closing_data = tempfile::tempdir().expect("a second data directory");
    let (wiring_b, _) = wiring();
    let leaving = holder(closing_data.path(), None, &wiring_b);
    leaving.closer.close();
    let path = closing_data.path().to_owned();
    let (wiring_c, _) = wiring();
    let (read, was_read) = mpsc::channel();
    let loser = std::thread::spawn(move || {
        acquire_in(&path, None, &wiring_c, None, |_| {
            read.send(()).expect("the test is waiting");
            late(Drained::Link("tidal://album/8".to_owned()))
        })
    });
    was_read
        .recv_timeout(crate::state::HANG_GUARD)
        .expect("the loser never read the launch events");
    drop(leaving);
    match loser.join().expect("the loser panicked") {
        Acquired::Running { late_link, .. } => {
            assert_eq!(late_link.as_deref(), Some("tidal://album/8"));
        }
        Acquired::Left => panic!("the loser gave its link up instead of holding the lock"),
    }
}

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

/// A candidate that fails for a reason other than absence outweighs an absent one, in either
/// order: the holder may sit behind it, and "nothing listens" would earn the retry meant for a
/// holder still binding.
#[test]
fn a_candidate_that_cannot_be_reached_outweighs_an_absent_one() {
    let dir = tempfile::tempdir().expect("a directory");
    let file = dir.path().join("f");
    std::fs::write(&file, b"").expect("a regular file");
    // A path under a regular file fails with `ENOTDIR`, root or not.
    let unreachable = file.join("a.sock");
    let absent = dir.path().join("absent.sock");
    for paths in [[unreachable.clone(), absent.clone()], [absent, unreachable]] {
        let attempt = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
        assert_eq!(attempt.link, HandOff::Failed, "{paths:?}");
    }
}

/// A path too long for a socket can never host a holder: it says nothing about one, and the
/// absent candidate beside it still reads as a holder that has not bound yet.
#[test]
fn a_candidate_too_long_for_a_socket_is_left_out_of_the_verdict() {
    let dir = tempfile::tempdir().expect("a directory");
    // As long as the whole address: no `sun_path` can hold it.
    let too_long = dir
        .path()
        .join("d".repeat(std::mem::size_of::<libc::sockaddr_un>()));
    let paths = [dir.path().join("absent.sock"), too_long.clone()];
    let attempt = connect_and_send(&paths, Some("tidal://album/1"), in_a_second());
    assert_eq!(attempt.link, HandOff::NoListener);

    // Alone, it leaves nothing to wait for: counted as absent, it would earn the retry.
    let attempt = connect_and_send(&[too_long], Some("tidal://album/1"), in_a_second());
    assert_eq!(attempt.link, HandOff::Failed);
}
