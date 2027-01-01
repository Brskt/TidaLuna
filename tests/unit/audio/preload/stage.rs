//! Tests for `src/audio/preload/stage.rs`, attached to it by `#[path]`.

use super::*;
use crate::audio::bandwidth::spawn_governor;
use crate::audio::preload::tests::{PRELOAD_TESTS, staged};
use crate::audio::preload::{PRELOAD_STATE, take_preloaded_if_match};
use crate::state::warm_process_globals;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

/// The page's handler runs on the UI thread: no runtime there, and the claim has to be in the
/// record before the call returns. The runtime thread is parked on `join`: nothing the call
/// spawned can have run, and only a transition the caller made itself can name the track.
#[tokio::test]
async fn a_preload_claims_on_the_calling_thread_without_a_runtime() {
    let _serialised = PRELOAD_TESTS.lock().await;
    crate::player::begin_load(crate::player::LoadOrigin::Local);
    let track = staged("https://cdn.invalid/media/track-b.flac?token=ONE");
    let rt = tokio::runtime::Handle::current();
    let named = std::thread::spawn({
        let track = track.clone();
        move || {
            cancel_preload();
            start_preload(&rt, track.clone(), GovernorHandle::ungoverned());
            preload_state()
                .staged_next()
                .is_some_and(|next| *next == track)
        }
    })
    .join()
    .expect("start_preload needed a runtime the UI thread does not have");
    // Retired before the runtime is polled again: no staging task ever starts.
    preload_state().reset();
    assert!(
        named,
        "the claim was deferred past the call, or a cancel retired it"
    );
}

/// The head-wait exit is the one return that never publishes the slot. Nothing can
/// ever read what the download keeps writing. Left running it accumulates the whole
/// track (this path lost its size ceiling when it became a streaming one), and none of
/// it is recoverable: the parked ciphertext reaches the disk cache only through the
/// buffer that becomes `current_buffer`, and this one never does. The bandwidth is
/// spent twice over, against the track being listened to, for bytes that are then
/// dropped.
///
/// Costs the full head timeout in wall clock: the deadline is a `std::time::Instant`,
/// which tokio's test clock cannot advance.
#[tokio::test]
async fn a_head_that_never_arrives_stops_its_download() {
    let _serialised = PRELOAD_TESTS.lock().await;
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        // A length far past the head target, then a body that stops short of it.
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n")
            .await
            .unwrap();
        sock.write_all(&[0u8; 1024]).await.unwrap();
        sock.flush().await.unwrap();
        std::future::pending::<()>().await;
    });

    let track = TrackInfo {
        url: format!("http://127.0.0.1:{port}/track.flac"),
        key: String::new(),
        format: "flac".to_string(),
        product_id: Some("product".to_string()),
        gains: crate::player::normalization::TrackGains::UNITY,
    };
    // Staging answers to an attempt now. The test claims one the way `start_preload` does:
    // without it, nothing would own the slot and the token would never be recorded at all.
    let attempt = preload_state()
        .claim(&track, crate::player::current_gen())
        .expect("nothing is staged, so the claim is granted");
    let outcome = stage_streaming(&track, attempt, &spawn_governor())
        .await
        .expect("a head that does not arrive is a refusal to stage, not a failed fetch");
    assert_eq!(outcome, StageOutcome::HeadTimedOut);

    let lock = PRELOAD_STATE.lock().unwrap_or_else(|e| e.into_inner());
    assert!(
        lock.data.is_none(),
        "nothing may be staged when the head never arrived"
    );
    assert!(
        lock.download_cancel
            .as_ref()
            .expect("the streaming branch records its token before downloading")
            .is_cancelled(),
        "the download outlived the only scope that could have read it"
    );
}

/// A staging download that ENDS before its head has to give the slot back at once.
///
/// This wait asks the token, and the token answers "someone asked me to stop", which a
/// download that ended on its own never says. It used to spend the whole deadline, and
/// the record published before it stayed adoptable for all eight seconds: a load taking it
/// gets a buffer that can never become playable, and pays its own wait to find out.
///
/// Driven through the 416 route because that is the one ending CLEANLY under the announced
/// length: a body cut short, then a reconnect the server answers "nothing left". No error
/// is ever set: `finished` alone says it is over, the case a token cannot see.
#[tokio::test]
async fn a_download_that_ends_before_its_head_gives_the_slot_back_at_once() {
    let _serialised = PRELOAD_TESTS.lock().await;
    warm_process_globals();
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let mut request = [0u8; 1024];
        // A length far past the head target, a body that stops short of it, then a close.
        // Against a declared length that is a framing error. The download reconnects.
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.read(&mut request).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n")
            .await
            .unwrap();
        sock.write_all(&[0u8; 1024]).await.unwrap();
        sock.flush().await.unwrap();
        drop(sock);
        // The reconnect is told the resource ends where the body already stopped, which the
        // download reads as a complete transfer: park what it has and finish.
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.read(&mut request).await;
        sock.write_all(b"HTTP/1.1 416 Range Not Satisfiable\r\nContent-Length: 0\r\n\r\n")
            .await
            .unwrap();
        sock.flush().await.unwrap();
    });

    let track = TrackInfo {
        url: format!("http://127.0.0.1:{port}/track.flac"),
        key: String::new(),
        format: "flac".to_string(),
        product_id: Some("product".to_string()),
        gains: crate::player::normalization::TrackGains::UNITY,
    };
    let attempt = preload_state()
        .claim(&track, crate::player::current_gen())
        .expect("nothing is staged, so the claim is granted");

    // The exit taken, not its duration: a clock here would also time the one-time IO of the
    // process globals this test is often first to touch.
    let outcome = stage_streaming(&track, attempt, &spawn_governor())
        .await
        .expect("a download that ended is a refusal to stage, not a failed fetch");
    assert_eq!(
        outcome,
        StageOutcome::Ended,
        "staging waited out its head deadline on a download that had already ended"
    );

    let lock = PRELOAD_STATE.lock().unwrap_or_else(|e| e.into_inner());
    assert!(
        lock.data.is_none(),
        "a published record whose download is over must not stay adoptable"
    );
    assert!(
        lock.download_cancel
            .as_ref()
            .expect("the streaming branch records its token before downloading")
            .is_cancelled(),
        "the slot went back while its token still claimed a download to stop"
    );
}

/// A load for the track being staged adopts the download already in flight.
///
/// This is the defect the change exists for. The slot used to be published only once the head
/// had landed. A load arriving inside that window (up to eight seconds) found nothing,
/// opened its own fetch of the same file, and left the staged one running to the end. One
/// track, two complete downloads, seen in a real session.
#[tokio::test]
async fn a_load_adopts_a_staging_download_before_its_head_lands() {
    let _serialised = PRELOAD_TESTS.lock().await;
    warm_process_globals();
    // Announces a large body, then sends far less than a head and stops: it holds the window
    // the defect lived in open for the length of the test.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        sock.write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n")
            .await
            .unwrap();
        sock.write_all(&[0u8; 1024]).await.unwrap();
        sock.flush().await.unwrap();
        std::future::pending::<()>().await;
    });

    let track = TrackInfo {
        url: format!("http://127.0.0.1:{port}/track.flac"),
        key: String::new(),
        format: "flac".to_string(),
        product_id: Some("product".to_string()),
        gains: crate::player::normalization::TrackGains::UNITY,
    };
    let attempt = preload_state()
        .claim(&track, crate::player::current_gen())
        .expect("nothing is staged, so the claim is granted");

    let staging = tokio::spawn({
        let track = track.clone();
        async move {
            let _ = stage_streaming(&track, attempt, &spawn_governor()).await;
        }
    });

    // The load arrives while the head is still missing, polled for as long as the staging waits:
    // the slot has to appear as soon as the download starts, not after the head wait it used to
    // sit behind. The staging's own head deadline ends the wait; the test keeps no clock.
    let mut adopted = None;
    while !staging.is_finished() {
        adopted = take_preloaded_if_match(&track).await;
        if adopted.is_some() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    staging.abort();

    let adopted =
        adopted.expect("the load found nothing and had to open a second download of the same file");
    assert!(
        adopted.buffer.written() < HEAD_TARGET_BYTES,
        "the head landed after all, so this run did not exercise the window it was written for"
    );

    preload_state().reset();
}
