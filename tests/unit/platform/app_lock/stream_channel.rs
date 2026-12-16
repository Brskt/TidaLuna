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

fn in_a_second() -> Instant {
    Instant::now() + Duration::from_secs(5)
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
