//! Tests for `src/connect/ws/client.rs`, attached to it by `#[path]`.

use super::*;
use crate::connect::testing::MockWsServer;
use std::time::Duration;

/// Longer than any bound a close is held to: past it, no task of the socket may be left.
const WITHIN: Duration = Duration::from_secs(10);

fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

async fn all_tasks_gone(base: usize) -> bool {
    let deadline = tokio::time::Instant::now() + WITHIN;
    while alive_tasks() > base && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    alive_tasks() <= base
}

/// A client dialled to `port`, its events dropped.
async fn dial(port: u16) -> WsClient {
    let (event_tx, _events) = mpsc::channel(8);
    WsClient::connect("127.0.0.1", port, true, event_tx)
        .await
        .unwrap()
}

fn kind(event: &WsClientEvent) -> &'static str {
    match event {
        WsClientEvent::Message { .. } => "message",
        WsClientEvent::ConnectionLost => "lost",
        WsClientEvent::Error(_) => "error",
    }
}

/// A device frame past the cap ends the connection loudly and reaches no one; a frame well
/// under it is delivered.
#[tokio::test]
async fn a_device_frame_past_the_cap_ends_the_connection_and_one_under_it_is_delivered() {
    let cases = [
        (MAX_DEVICE_FRAME_BYTES / 2, vec!["message"]),
        (MAX_DEVICE_FRAME_BYTES * 2, vec!["error", "lost"]),
    ];
    for (pad, expected) in cases {
        use futures_util::SinkExt;
        let (_ws, mut events, mut peer) = client_and_peer().await;
        // The client may drop the connection before the frame is written out: the send's own
        // outcome is not what is tested.
        let _ = peer.send(padded("notifyMediaChanged", pad)).await;

        let mut seen = Vec::new();
        for _ in 0..expected.len() {
            let event = tokio::time::timeout(WITHIN, events.recv())
                .await
                .unwrap_or_else(|_| panic!("pad {pad}: no event after {seen:?}"))
                .expect("the channel is open");
            seen.push(kind(&event));
        }
        assert_eq!(seen, expected, "pad {pad}");
    }
}

type Peer = tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>;

/// A client dialled in plain WebSocket, its events, and the device's end of the socket.
async fn client_and_peer() -> (WsClient, mpsc::Receiver<WsClientEvent>, Peer) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (event_tx, events) = mpsc::channel(8);
    let dialing =
        tokio::spawn(async move { WsClient::connect("127.0.0.1", port, true, event_tx).await });
    let (tcp, _) = listener.accept().await.unwrap();
    let peer = tokio_tungstenite::accept_async(tcp).await.unwrap();
    (dialing.await.unwrap().expect("dial"), events, peer)
}

/// A device frame of `command` padded to about `bytes`.
fn padded(command: &str, bytes: usize) -> WsMessage {
    let frame = serde_json::json!({ "command": command, "pad": "x".repeat(bytes) });
    WsMessage::Text(frame.to_string().into())
}

/// The command of the next frame the consumer is handed within `within`, if one comes.
async fn next_command(
    events: &mut mpsc::Receiver<WsClientEvent>,
    within: Duration,
) -> Option<(String, WsClientEvent)> {
    let event = tokio::time::timeout(within, events.recv()).await.ok()??;
    let WsClientEvent::Message { frame, .. } = &event else {
        return None;
    };
    Some((frame["command"].as_str()?.to_owned(), event))
}

/// A device frame of 200 KiB: one fits the 256 KiB inbound budget, two do not.
const LARGE: usize = 200 * 1024;

/// A device that outruns the consumer parks the reader on unparsed text: a frame waits while the
/// one before it is held, and goes on once that one is handled.
#[tokio::test]
async fn a_device_outrunning_the_consumer_parks_the_reader_before_the_parse() {
    use futures_util::SinkExt;
    let (_ws, mut events, mut peer) = client_and_peer().await;

    peer.send(padded("n0", LARGE)).await.unwrap();
    let (command, first) = next_command(&mut events, WITHIN)
        .await
        .expect("the first frame");
    assert_eq!(command, "n0");
    peer.send(padded("n1", LARGE)).await.unwrap();
    assert!(
        next_command(&mut events, Duration::from_millis(300))
            .await
            .is_none(),
        "a second large frame came through while the first was held"
    );

    drop(first);
    let (command, _second) = next_command(&mut events, WITHIN)
        .await
        .expect("the second frame once the first was handled");
    assert_eq!(command, "n1");
}

/// A device presenting TIDAL's certificate without its key is not dialled: the dial a session
/// takes, TLS and all, refuses its handshake. On the real clock, on purpose: from 2031-05-16 the
/// certificate our receiver presents has expired, and this fails on it.
#[tokio::test]
async fn a_device_without_its_certificates_key_is_not_dialled() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let acceptor = crate::connect::testing::keyless_tls_acceptor(&[&rustls::version::TLS13]);
    tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.unwrap();
        let _ = acceptor.accept(tcp).await;
    });
    let (event_tx, _events) = mpsc::channel(8);

    let Err(refused) = WsClient::connect("127.0.0.1", port, false, event_tx).await else {
        panic!("a keyless device was dialled");
    };
    let bad_signature = matches!(
        refused.downcast_ref::<tokio_tungstenite::tungstenite::Error>(),
        Some(tokio_tungstenite::tungstenite::Error::Io(io))
            if crate::connect::testing::is_bad_signature(io)
    );
    assert!(bad_signature, "{refused:?}");
}

/// What was queued when the last holder let go is written, then the Close follows: a client closed
/// on the spot would drop the queue, and the end of a session sent a moment before with it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn dropping_the_last_holder_writes_what_is_queued_then_closes() {
    let mut server = MockWsServer::new().await.unwrap();
    let base = alive_tasks();
    let dialing = tokio::spawn(dial(server.port()));
    let mut conn = server.accept().await.expect("accept");
    let ws = dialing.await.unwrap();
    // Past the heartbeat's first Ping: it is parked in its tick.
    tokio::time::sleep(Duration::from_millis(300)).await;
    for i in 0..3 {
        ws.send_raw(serde_json::json!({ "command": format!("m{i}") }))
            .await
            .unwrap();
    }

    drop(ws);

    assert_eq!(
        conn.wire_until_end(Duration::from_secs(5)).await,
        vec!["m0", "m1", "m2", "<close>", "<eof>"]
    );
    assert!(
        all_tasks_gone(base).await,
        "the heartbeat outlived the client"
    );
}

/// The reply to the peer's Close owes nothing to the writer, whose close a frame it had yet to
/// flush makes fail before the reply goes out. Here no writer runs at all: the reader writes it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_reader_answers_the_peers_close_without_the_writer() {
    let mut server = MockWsServer::new().await.unwrap();
    let url = server.url();
    let dialing =
        tokio::spawn(async move { tokio_tungstenite::connect_async(url).await.unwrap().0 });
    let mut conn = server.accept().await.expect("accept");
    let (_write, read) = dialing.await.unwrap().split();
    let (event_tx, _events) = mpsc::channel(8);
    tokio::spawn(read_task(
        read,
        Arc::new(PendingRequests::new()),
        event_tx,
        InboundBudget::new(MAX_DEVICE_FRAME_BYTES, MAX_DEVICE_FRAME_BYTES).unwrap(),
        Arc::default(),
        Arc::default(),
        CancellationToken::new(),
        CancellationToken::new(),
    ));

    assert_eq!(
        conn.close_then_wire_until_end(Duration::from_secs(5)).await,
        vec!["<close>", "<eof>"]
    );
}

/// The close is bounded: a device that stopped reading, its window full, never answers the Close
/// and holds the writer parked in a send. The deadline has to cancel it, as the read side that was
/// to end the close cannot free it, and leave no task of the socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_stopped_reading_does_not_hold_the_writer() {
    let base = alive_tasks();
    let (ws, _peer) = parked_writer().await;

    drop(ws);

    assert!(all_tasks_gone(base).await, "a task outlived the deadline");
}

/// A client whose writer is parked in a send to a peer whose window is full, and that peer.
async fn parked_writer() -> (
    WsClient,
    tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
) {
    let socket = tokio::net::TcpSocket::new_v4().unwrap();
    socket.set_recv_buffer_size(4096).unwrap();
    socket.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let listener = socket.listen(1).unwrap();
    let port = listener.local_addr().unwrap().port();
    let dialing = tokio::spawn(dial(port));
    let (tcp, _) = listener.accept().await.unwrap();
    let peer = tokio_tungstenite::accept_async(tcp).await.unwrap();
    let ws = dialing.await.unwrap();
    // Past what the socket buffers hold: the writer parks, the rest waits in the queue.
    let pad = "y".repeat(256 * 1024);
    for _ in 0..40 {
        ws.queue_command(serde_json::json!({ "command": "notifyQueueChanged", "pad": pad }))
            .unwrap();
    }
    (ws, peer)
}

fn a_command() -> serde_json::Value {
    serde_json::json!({ "command": "next" })
}

/// A flood of commands still leaves room for every heartbeat Ping up to its verdict and for both
/// session ends, but for nothing beyond those.
#[tokio::test(start_paused = true)]
async fn a_flood_of_commands_leaves_the_heartbeat_and_both_session_ends_their_places() {
    let (ws, mut queue) = WsClient::stalled();
    let mut held = Vec::new();
    let refused = loop {
        match ws.queue_command(a_command()) {
            Ok(reply) => held.push(reply),
            Err(refused) => break refused,
        }
    };
    assert!(
        matches!(refused, SendError::Full(Full::Queue)),
        "{refused:?}"
    );

    // A separate `alive` flag: the heartbeat verdict clears it, and clearing the client's own flag
    // would make it refuse the ends below.
    let alive = Arc::new(AtomicBool::new(true));
    crate::connect::ws::heartbeat::run(ws.write_tx.clone(), Arc::default(), alive, || async {})
        .await;
    for _ in 0..2 {
        ws.queue_raw(serde_json::json!({ "command": "endSession" }))
            .expect("a place is kept for an end");
    }
    assert!(
        ws.queue_raw(serde_json::json!({ "command": "endSession" }))
            .is_err()
    );

    let pings = std::iter::from_fn(|| queue.try_recv().ok())
        .filter(|frame| matches!(frame, WsMessage::Ping(_)))
        .count();
    assert_eq!(pings, consts::MAX_UNANSWERED_PINGS as usize);
}

/// Past `MAX_IN_FLIGHT` the next command is refused with the 503 the renderer reads; abandoning an
/// answer frees a place.
#[tokio::test]
async fn a_connection_holds_at_most_its_cap_of_unanswered_commands() {
    let (ws, mut queue) = WsClient::stalled();
    let mut held = Vec::new();
    for _ in 0..crate::connect::ws::pending::MAX_IN_FLIGHT {
        held.push(
            ws.queue_command(a_command())
                .expect("a place under the cap"),
        );
        while queue.try_recv().is_ok() {}
    }

    let Err(refused) = ws.queue_command(a_command()) else {
        panic!("a command past the cap was taken");
    };
    assert!(matches!(refused, SendError::Full(Full::Registry)));
    assert_eq!(refused.status(), 503);

    held.pop();
    assert!(ws.queue_command(a_command()).is_ok());
}

/// The read side ends on the peer's Close while the writer is parked: nothing can be written after
/// it, and the end of reading frees the writer.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_stopped_reading_and_closed_does_not_hold_the_writer() {
    use futures_util::SinkExt;
    let base = alive_tasks();
    let (ws, mut peer) = parked_writer().await;
    tokio::time::sleep(Duration::from_millis(300)).await;

    peer.send(tokio_tungstenite::tungstenite::Message::Close(None))
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(500)).await;
    drop(ws);

    assert!(
        all_tasks_gone(base).await,
        "the writer outlived the end of reading ({} tasks)",
        alive_tasks()
    );
}
