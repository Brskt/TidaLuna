//! Tests for the failure text the load paths publish, attached to them by `#[path]`.
//!
//! A media url's query is a time-bounded CDN credential, and `reqwest::Error`'s own `Display`
//! appends the whole url. None of these strings stays in Rust: each rides `MediaError` into the
//! renderer's JS realm, which is unconditional, and out over the Connect socket to every
//! controller on the network.
//!
//! `tests/unit/util.rs` already pins `network_error_text` itself. That test cannot fail for a
//! call site that never calls it, which is how five arms in `src/player/load/` went raw while
//! the helper sat one module away. These drive the real functions instead.

use super::sources::start_stream_load;
use super::{LoadContext, PlayerCommand, ResumePolicy, SegmentUrls};
use crate::player::{LoadOrigin, Player, PlayerEvent};
use std::sync::{Arc, Mutex};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio_util::sync::CancellationToken;

/// Binds a listener that answers one request with a complete, empty 200, then closes. Nothing
/// between the init fetch and the segment loop examines the bytes it returned, so an empty body
/// is a perfectly successful init and the segment arms become reachable.
async fn complete_response_port() -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
            .await;
        let _ = sock.flush().await;
    });
    port
}

/// Binds a listener that promises a megabyte, delivers ten bytes, then drops the socket. The
/// unfinished body is what fails `r.bytes()`, and that is a different arm from a refused
/// connection: reqwest re-attaches the url when it wraps a body error, where the streaming API
/// never carries one at all. Testing only the refused-connection shape would miss it.
async fn truncated_response_port() -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 1048576\r\n\r\nten bytes.")
            .await;
        let _ = sock.flush().await;
    });
    port
}

/// The one-segment list every DASH test here loads: a list must not be empty to be built at all.
fn one_segment(url: String) -> SegmentUrls {
    SegmentUrls::new(vec![url]).expect("a non-empty segment list")
}

/// A `Player` whose events land in a vector the caller can poll.
///
/// Construction opens no audio device and needs no CEF. It does spawn the command thread, and
/// that thread has no shutdown path: `PlayerThread::run` is a loop with no exit, `Player` has no
/// `Drop`, and the `JoinHandle` is discarded at birth. Each of these lives until the test binary
/// does. That cost buys the only route to `load_dash`, which unlike `start_stream_load` is a
/// method whose fetch lives inline in a spawned closure.
fn spying_player() -> (Player, Arc<Mutex<Vec<PlayerEvent>>>) {
    let events: Arc<Mutex<Vec<PlayerEvent>>> = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let player = Player::new(
        move |ev| sink.lock().unwrap_or_else(|e| e.into_inner()).push(ev),
        tokio::runtime::Handle::current(),
    );
    (player, events)
}

/// Waits for the load to settle and hands back its failure text. The fetch runs on the runtime
/// while the callback fires from the command thread, so the event lands on neither of them;
/// polling a spy against a deadline is how the rest of this suite waits on the same shape.
async fn settled_error(events: &Arc<Mutex<Vec<PlayerEvent>>>) -> String {
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(5);
    loop {
        let seen = events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .find_map(|ev| match ev {
                PlayerEvent::MediaError { error, .. } => Some(error.clone()),
                _ => None,
            });
        if let Some(error) = seen {
            return error;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the load never settled into a MediaError"
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
}

/// `SECRET` stands in for the signature every real media url carries, and the host for the CDN
/// edge. A failure text may name neither, and still has to say something a listener can act on.
fn assert_no_credential(error: &str) {
    assert!(
        !error.contains("SECRET"),
        "the credential survived into the failure text: {error}"
    );
    assert!(
        !error.contains("127.0.0.1"),
        "the url survived into the failure text: {error}"
    );
    assert!(
        !error.is_empty(),
        "the failure still has to say something a listener can act on"
    );
}

/// Every load in this file mints a generation, and both `is_stale()` and the `LoadFailed`
/// handler drop anything whose generation is no longer current. A mint from a parallel test
/// would swallow the event under test and leave the poll to time out against a defect that
/// was never there.
///
/// `Player::load_dash` also publishes into `CURRENT_TRACK`, whose every other writer takes its
/// fixture: taken here after `PRELOAD_TESTS`, as `CurrentTrackSlot` orders them, it keeps a
/// parallel test's fade clear.
///
/// The process globals are opened here too, before any deadline starts: the media client's root
/// certificates and the cache a load looks up first were read inside the load task's first poll,
/// on the runtime that drives the wait, and with those files cold that outlasted the deadline.
async fn serialised() -> (
    tokio::sync::MutexGuard<'static, ()>,
    crate::state::current_track_fixture::CurrentTrackSlot,
) {
    let preload = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    crate::state::warm_process_globals();
    (
        preload,
        crate::state::current_track_fixture::CurrentTrackSlot::clear(),
    )
}

#[tokio::test]
async fn a_refused_connection_publishes_no_credential() {
    let _serialised = serialised().await;

    let (cmd_tx, cmd_rx) = std::sync::mpsc::channel::<PlayerCommand>();
    let ctx = LoadContext {
        load_gen: crate::player::current_gen(),
        event_seq: 0,
        load_start: std::time::Instant::now(),
        resume_policy: ResumePolicy::Disabled,
        auto_play: true,
        cmd_tx,
        format: "flac".to_string(),
        product_id: None,
        gains: crate::player::normalization::TrackGains::UNITY,
        cancel_token: CancellationToken::new(),
        governor: crate::audio::bandwidth::GovernorHandle::ungoverned(),
        budget: crate::util::byte_cap::ByteBudget::new(crate::audio::download::LOAD_BYTE_BUDGET),
    };

    // Port 1 refuses the connection, failing the request before a response exists.
    let url = "http://127.0.0.1:1/track.flac?token=SECRET&exp=1";
    start_stream_load(&ctx, url, "", "track-a").await;

    let Ok(PlayerCommand::LoadFailed { error, code, .. }) = cmd_rx.try_recv() else {
        panic!("a refused connection has to settle the load, and nothing else was published");
    };
    assert_no_credential(&error);
    assert_eq!(code, crate::player::MediaErrorCode::NoConnection);
}

/// What a DASH fetch meets: port 1 refuses the connection, the others answer whole or cut short.
#[derive(Clone, Copy)]
enum Server {
    Refusing,
    Complete,
    Truncated,
}

async fn port(server: Server) -> u16 {
    match server {
        Server::Refusing => 1,
        Server::Complete => complete_response_port().await,
        Server::Truncated => truncated_response_port().await,
    }
}

/// A DASH load's failure text never carries the signed url, whichever fetch fails: a refused
/// connection or a truncated body, on the init or on its one segment (also the safe count, since
/// `buffered` returns on the first error without draining the rest). The credential rides the
/// failing side only.
#[tokio::test]
async fn a_failed_dash_load_publishes_no_credential_on_any_arm() {
    const SIGNED: &str = "?token=SECRET&exp=1";
    for ((init_server, init_query), (segment_server, segment_query)) in [
        ((Server::Refusing, SIGNED), (Server::Refusing, "")),
        ((Server::Truncated, SIGNED), (Server::Refusing, "")),
        ((Server::Complete, ""), (Server::Refusing, SIGNED)),
        ((Server::Complete, ""), (Server::Truncated, SIGNED)),
    ] {
        let _serialised = serialised().await;
        let (player, events) = spying_player();
        let init = port(init_server).await;
        let segment = port(segment_server).await;

        player.load_dash(
            format!("http://127.0.0.1:{init}/init.mp4{init_query}"),
            one_segment(format!(
                "http://127.0.0.1:{segment}/seg-0.m4s{segment_query}"
            )),
            "flac".to_string(),
            None,
            crate::player::normalization::TrackGains::UNITY,
            LoadOrigin::Local,
        );

        assert_no_credential(&settled_error(&events).await);
    }
}

/// The Connect receiver tells its own load's events from a previous load's by the seq the load
/// answered. A failure carrying a lower seq would be dropped as an earlier load's, and the
/// cast's own track would sit in `Preparing` with no one told it cannot play.
#[tokio::test]
async fn a_failed_load_names_the_seq_the_load_answered() {
    let _serialised = serialised().await;
    let (player, events) = spying_player();

    let seq = player.load_dash(
        "http://127.0.0.1:1/init.mp4".to_string(),
        one_segment("http://127.0.0.1:1/seg-0.m4s".to_string()),
        "flac".to_string(),
        None,
        crate::player::normalization::TrackGains::UNITY,
        LoadOrigin::Local,
    );

    settled_error(&events).await;
    let failure_seq = events
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .iter()
        .find_map(|ev| match ev {
            PlayerEvent::MediaError { seq, .. } => Some(*seq),
            _ => None,
        });
    assert_eq!(failure_seq, Some(seq), "the failure named another load");
}

/// The words every budget refusal carries, whichever request met it.
const OVER_BUDGET: &str = "one load may fetch";

/// Binds a listener that answers 1000 bytes for any part.
async fn dash_parts_port() -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut sock, _)) = listener.accept().await {
            tokio::spawn(async move {
                let mut request = [0u8; 1024];
                let _ = sock.read(&mut request).await;
                let head = "HTTP/1.1 200 OK\r\nContent-Length: 1000\r\nConnection: close\r\n\r\n";
                let _ = sock.write_all(head.as_bytes()).await;
                let _ = sock.write_all(&[0u8; 1000]).await;
                let _ = sock.flush().await;
            });
        }
    });
    port
}

/// A plugin names a DASH load's parts, and the same object may stand behind each of them: the
/// parts in flight draw on one budget, and the total stops at it whatever the list repeats.
#[tokio::test]
async fn dash_parts_share_one_load_budget() {
    let _serialised = serialised().await;
    let (player, events) = spying_player();
    let player = player.with_load_budget(1500);
    let port = dash_parts_port().await;

    player.load_dash(
        format!("http://127.0.0.1:{port}/init.mp4"),
        SegmentUrls::new(vec![format!("http://127.0.0.1:{port}/seg-0.m4s")])
            .expect("a non-empty segment list"),
        "flac".to_string(),
        None,
        crate::player::normalization::TrackGains::UNITY,
        LoadOrigin::Local,
    );

    let error = settled_error(&events).await;
    assert!(error.contains(OVER_BUDGET), "{error}");
}

/// The budget reaches the stream load: a length past it fails the load at the send, rather than
/// streaming into RAM until the server stops.
#[tokio::test]
async fn a_declared_length_past_the_load_budget_fails_the_load() {
    let _serialised = serialised().await;
    let (player, events) = spying_player();
    let player = player.with_load_budget(1024 * 1024);
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(b"HTTP/1.1 200 OK\r\nContent-Length: 10485760\r\n\r\n")
            .await;
        let _ = sock.flush().await;
        std::future::pending::<()>().await;
    });

    player.load_and_play(
        crate::state::StreamSource {
            url: format!("http://127.0.0.1:{port}/track.flac"),
            format: "flac".to_string(),
            key: String::new(),
        },
        None,
        LoadOrigin::Local,
    );

    let error = settled_error(&events).await;
    assert!(error.contains(OVER_BUDGET), "{error}");
}

/// Binds a listener that answers one request with a 429 and closes.
async fn rate_limited_port() -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let (mut sock, _) = listener.accept().await.unwrap();
        let mut request = [0u8; 1024];
        let _ = sock.read(&mut request).await;
        let _ = sock
            .write_all(
                b"HTTP/1.1 429 Too Many Requests\r\nContent-Length: 0\r\nConnection: close\r\n\r\n",
            )
            .await;
        let _ = sock.flush().await;
    });
    port
}

/// A stream the host refuses with 429 settles its load like any other refused fetch. The SDK's
/// `mediaduration` await, Shaka's `durationchange` await and a Connect receiver's pending track
/// have no timeout between them: a load nobody settles leaves all three waiting for good.
#[tokio::test]
async fn a_rate_limited_stream_settles_the_load_it_refused() {
    let _serialised = serialised().await;
    let (player, events) = spying_player();
    let port = rate_limited_port().await;

    let seq = player.load_and_play(
        crate::state::StreamSource {
            url: format!("http://127.0.0.1:{port}/track.flac"),
            format: "flac".to_string(),
            key: String::new(),
        },
        Some("120002099".to_string()),
        LoadOrigin::Local,
    );

    let deadline = std::time::Instant::now() + crate::state::HANG_GUARD;
    loop {
        let settled = events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|ev| {
                matches!(
                    ev,
                    PlayerEvent::Duration(d, s, Some(id)) if *d == 0.0 && *s == seq && id == "120002099"
                )
            });
        if settled {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "the refused load was never settled: {:?}",
            events.lock().unwrap_or_else(|e| e.into_inner())
        );
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    // The renderer refuses a track it loaded itself on the name this failure carries.
    assert!(
        events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .iter()
            .any(|ev| matches!(
                ev,
                PlayerEvent::MediaError { seq: s, product_id: Some(id), .. }
                    if *s == seq && id == "120002099"
            )),
        "the refusal named neither its load nor its track"
    );
}
