//! Tests for `src/audio/download/stream.rs`, attached to it by `#[path]`.

use super::*;
use crate::audio::bandwidth::GovernorHandle;
use crate::player::buffer::DownloadOwner;
use crate::state::{HANG_GUARD, warm_process_globals};
use crate::util::byte_cap::ByteBudget;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// A seek past the frontier restarts the download, and a request that cannot leave (refused port,
/// dead route) makes `reqwest` stamp its own error with the url it tried. The bypass packet loops
/// carry that into `MediaError`, which crosses into the renderer's JS realm and out over the
/// Connect socket, and the query is a time-bounded credential.
#[tokio::test]
async fn a_refused_range_restart_publishes_no_credential() {
    use std::io::{Read as _, Seek as _};
    warm_process_globals();

    // Answers a head, then stops talking: the download parks on `stream.next()`, which is the
    // state a restart interrupts. The length it announces never arrives.
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n")
            .await;
        let _ = sock.write_all(&[0u8; 1024]).await;
        let _ = sock.flush().await;
        std::future::pending::<()>().await;
    });

    let resp = crate::state::HTTP_CLIENT_PRELOAD
        .get(
            format!("http://127.0.0.1:{port}/track.flac"),
            &ByteBudget::new(crate::audio::download::LOAD_BYTE_BUDGET),
        )
        .send()
        .await
        .expect("the fixture accepts the first request");

    let (buffer, writer) = crate::player::buffer::RamBuffer::new(
        1_048_576,
        DownloadOwner::Preload,
        CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );

    // `download_stream` never issues the first request - it is handed one already open. The
    // restart resolves its target from this argument instead, so a refused port here fails the
    // restart alone while the transfer already in flight stays healthy.
    let download = tokio::spawn(download_stream(
        resp,
        "http://127.0.0.1:1/track.flac?token=SECRET&exp=1".to_string(),
        String::new(),
        writer,
    ));

    // The head must land before the seek: a cursor inside the lookahead makes the reader wait
    // for bytes rather than move the download, and no restart would ever be armed.
    tokio::time::timeout(HANG_GUARD, async {
        while !matches!(
            buffer.head_status(1024),
            crate::player::buffer::HeadStatus::Landed
        ) {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the fixture never delivered its first chunk");

    // Past the frontier plus the 32 KiB lookahead. The read parks, so it cannot share the
    // runtime that is driving the download.
    let mut reader = buffer.clone();
    std::thread::spawn(move || {
        reader
            .seek(std::io::SeekFrom::Start(1024 + 64 * 1024))
            .expect("seeking a RamBuffer moves its cursor and nothing else");
        let mut sink = [0u8; 64];
        let _ = reader.read(&mut sink);
    });

    download.await.expect("the download task must not panic");

    let mut settled = buffer.clone();
    settled.seek(std::io::SeekFrom::Start(1024)).unwrap();
    let mut sink = [0u8; 64];
    let text = settled
        .read(&mut sink)
        .expect_err("a refused restart ends the download, and a read past its bytes carries that")
        .to_string();

    assert!(
        !text.contains("SECRET"),
        "the credential survived into the failure text: {text}"
    );
    assert!(
        !text.contains("127.0.0.1"),
        "the url survived into the failure text: {text}"
    );
}

/// The network drops for longer than the eight reconnects last, and comes back with audio still
/// held, to a 503 and then to 403s until the page re-signs the url: the track plays on. A refused
/// url is sent again only for a waiting reader. The outage is real, like the reconnects.
#[tokio::test]
async fn a_network_back_before_the_held_audio_runs_out_loses_nothing() {
    use std::io::Read as _;
    const HALF: usize = 1024;
    const OUTAGE: std::time::Duration = std::time::Duration::from_secs(10);
    warm_process_globals();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/track.flac");
    let _slot = crate::state::current_track_fixture::CurrentTrackSlot::holding(
        crate::state::RetainedTrack {
            track: crate::audio::preload::tests::staged(&url),
            load_gen: 0,
        },
    );
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    tokio::spawn(async move {
        let mut request = [0u8; 1024];
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.read(&mut request).await;
        let head = format!("HTTP/1.1 200 OK\r\nContent-Length: {}\r\n\r\n", 2 * HALF);
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&[1u8; HALF]).await.unwrap();
        drop(sock);
        let cut = std::time::Instant::now();
        let mut status = "503 Service Unavailable";
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            let read = sock.read(&mut request).await.unwrap();
            // Closed with no answer while the network is down.
            if cut.elapsed() < OUTAGE {
                continue;
            }
            if String::from_utf8_lossy(&request[..read]).contains("token=new") {
                let head =
                    format!("HTTP/1.1 206 Partial Content\r\nContent-Length: {HALF}\r\n\r\n");
                sock.write_all(head.as_bytes()).await.unwrap();
                sock.write_all(&[2u8; HALF]).await.unwrap();
                continue;
            }
            let _ = asked_tx.send(());
            let head = format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\n\r\n");
            sock.write_all(head.as_bytes()).await.unwrap();
            status = "403 Forbidden";
        }
    });

    let resp = crate::state::HTTP_CLIENT_PLAYBACK
        .get(
            &url,
            &ByteBudget::new(crate::audio::download::LOAD_BYTE_BUDGET),
        )
        .send()
        .await
        .expect("the fixture accepts the first request");
    let (mut buffer, writer) = crate::player::buffer::RamBuffer::new(
        2 * HALF as u64,
        DownloadOwner::Playback,
        CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );
    tokio::spawn(download_stream(resp, url.clone(), String::new(), writer));
    let mut next_ask = async || {
        tokio::time::timeout(HANG_GUARD, asked.recv())
            .await
            .expect("the download stopped asking")
    };

    next_ask().await;
    next_ask().await;
    // Longer than the longest backoff, with nobody waiting.
    let quiet = tokio::time::timeout(std::time::Duration::from_secs(3), next_ask()).await;
    assert!(quiet.is_err(), "the refused url was sent again");

    let heard = tokio::task::spawn_blocking(move || {
        let mut heard = Vec::new();
        buffer.read_to_end(&mut heard).map(|_| heard)
    });
    next_ask().await;
    crate::player::refresh_retained_credential(
        crate::state::CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .retained_mut(),
        crate::player::canonical_track_id(&url),
        &format!("{url}?token=new"),
        "",
        None,
    );
    assert_eq!(
        heard
            .await
            .unwrap()
            .expect("the download gave up with audio still held"),
        [[1u8; HALF], [2u8; HALF]].concat()
    );
}

/// A range request that has no answer yet is still a lost host: a seek made now scans the held
/// bytes instead of jumping past them. Cut in the end, or told to come back later, it is asked
/// again and gets its bytes.
#[tokio::test]
async fn an_unanswered_restart_keeps_the_host_lost() {
    for end in [
        "",
        "HTTP/1.1 503 Service Unavailable\r\nContent-Length: 0\r\n\r\n",
    ] {
        restart_waited_out(end).await;
    }
}

/// `end` is how the server ends the restart it left unanswered.
async fn restart_waited_out(end: &'static str) {
    use std::io::{Read as _, Seek as _};
    warm_process_globals();

    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let url = format!("http://127.0.0.1:{port}/track.flac");
    let (asked_tx, mut asked) = tokio::sync::mpsc::unbounded_channel();
    let (back_tx, back) = tokio::sync::oneshot::channel();
    // A head then a cut; the reconnect and the restart are taken and not answered until `back`.
    tokio::spawn(async move {
        let mut silent = Vec::new();
        let mut request = [0u8; 1024];
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.read(&mut request).await;
        let head = "HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\n";
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&[0u8; 1024]).await.unwrap();
        drop(sock);
        for _ in 0..2 {
            let (mut sock, _) = listener.accept().await.unwrap();
            let _ = sock.read(&mut request).await;
            let _ = asked_tx.send(());
            silent.push(sock);
        }
        let _ = back.await;
        let mut restart = silent.pop().unwrap();
        restart.write_all(end.as_bytes()).await.unwrap();
        drop(restart);
        let (mut sock, _) = listener.accept().await.unwrap();
        let _ = sock.read(&mut request).await;
        let head = "HTTP/1.1 206 Partial Content\r\nContent-Length: 524288\r\n\r\n";
        sock.write_all(head.as_bytes()).await.unwrap();
        sock.write_all(&[7u8; 8]).await.unwrap();
        std::future::pending::<()>().await;
    });

    let resp = crate::state::HTTP_CLIENT_PRELOAD
        .get(
            &url,
            &ByteBudget::new(crate::audio::download::LOAD_BYTE_BUDGET),
        )
        .send()
        .await
        .expect("the fixture accepts the first request");
    let (buffer, writer) = crate::player::buffer::RamBuffer::new(
        1_048_576,
        DownloadOwner::Preload,
        CancellationToken::new(),
        GovernorHandle::ungoverned(),
    );
    tokio::spawn(download_stream(resp, url.clone(), String::new(), writer));
    let decoder = buffer.clone().with_reader_cancel(Default::default());
    let mut next_ask = async || {
        tokio::time::timeout(HANG_GUARD, asked.recv())
            .await
            .expect("the download stopped asking")
    };

    next_ask().await;
    assert!(decoder.lost_host(), "the cut");
    let mut far = buffer.clone();
    let heard = tokio::task::spawn_blocking(move || {
        let mut heard = [0; 8];
        far.seek(std::io::SeekFrom::Start(512 * 1024)).unwrap();
        far.read_exact(&mut heard).map(|()| heard)
    });
    next_ask().await;
    let lost = decoder.lost_host();
    let _ = back_tx.send(());
    let heard = heard.await.unwrap();
    buffer.cancel();
    assert!(lost, "the restart forgot the loss");
    assert_eq!(heard.expect("the restart was given up"), [7; 8], "{end}");
}
