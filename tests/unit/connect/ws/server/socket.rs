//! Tests for `src/connect/ws/server/socket.rs`, attached to it by `#[path]`.

use crate::connect::ws::server::fixture::ProbedListener;
use crate::connect::ws::server::peer::{
    connect_peer, drain, hear_to_the_end, next_event, start_on_any_port,
};
use crate::connect::ws::server::{ClientEvent, Policy, WsServer};
use futures_util::{SinkExt, StreamExt};
use std::num::NonZeroUsize;
use std::time::Duration;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// A phone's Close is answered before its socket goes: the reply is the reader's to write, the
/// writer being aborted with the entry the disconnect removes.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peers_close_is_answered() {
    let (events_tx, events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    drain(events);
    let (mut write, read) = connect_peer(port, 1 << 16).await.split();

    write.send(WsMessage::Close(None)).await.unwrap();
    let heard = tokio::time::timeout(Duration::from_secs(5), hear_to_the_end(read))
        .await
        .expect("the socket ends");
    assert!(heard.closed, "the server answered the Close");

    server.shutdown().await;
}

/// A socket's events, from a peer that sends a command and closes while the map is held, the way
/// `send_to_each` holds it: its connect comes first, alone, and the rest follows once the map is let
/// go, in the order the peer sent it, with no entry left behind.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_socket_is_heard_connected_before_anything_its_read_loop_sends() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    let held = server.clients.read().await;
    let mut peer = connect_peer(port, 1 << 16).await;
    let first = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    let Ok(Some(ClientEvent::Connected(id))) = first else {
        panic!("the connect was not heard first")
    };
    let command = serde_json::json!({ "command": "getQueue" });
    peer.send(WsMessage::Text(command.to_string().into()))
        .await
        .unwrap();
    peer.close(None).await.unwrap();
    let early = tokio::time::timeout(Duration::from_millis(300), events.recv()).await;
    assert!(
        early.is_err(),
        "the read loop ran before the socket's entry was in"
    );
    drop(held);
    let message = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(
        matches!(message, Ok(Some(ClientEvent::Message { socket_id, .. })) if socket_id == id),
        "the command did not follow the connect"
    );
    let end = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(
        matches!(end, Ok(Some(ClientEvent::Disconnected(socket_id))) if socket_id == id),
        "the disconnect did not follow the command"
    );
    assert!(
        server.clients.read().await.is_empty(),
        "the entry outlived its read loop"
    );
    server.shutdown().await;
}

/// The server under `policy`, on the port the kernel gave its listener.
async fn start_with(events_tx: mpsc::Sender<ClientEvent>, policy: Policy) -> (WsServer, u16) {
    let (listener, _) = ProbedListener::bind().await;
    let port = listener.port();
    match WsServer::serve_with(listener, events_tx, policy) {
        Ok(server) => (server, port),
        Err(e) => panic!("the server did not start: {e:#}"),
    }
}

/// A socket that never says a word holds neither the next client nor its own seat for long: the
/// handshakes run apart from the accept, under their deadline.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_silent_socket_does_not_stop_the_next_client_and_is_released_at_the_deadline() {
    use tokio::io::AsyncReadExt;
    let (events_tx, mut events) = mpsc::channel(64);
    // Longer than the next client's wait: a handshake run inside the accept would hold it past.
    let deadline = Duration::from_secs(3);
    let policy = Policy {
        handshake_deadline: deadline,
        ..Policy::default()
    };
    let (mut server, port) = start_with(events_tx, policy).await;
    let mut silent = tokio::net::TcpStream::connect(("127.0.0.1", port))
        .await
        .unwrap();

    let next = tokio::time::timeout(Duration::from_secs(2), connect_peer(port, 1 << 16)).await;
    assert!(next.is_ok(), "the next client waited on the silent one");
    assert!(
        matches!(next_event(&mut events).await, ClientEvent::Connected(_)),
        "the next client was not heard"
    );
    let mut byte = [0u8; 1];
    let ended =
        tokio::time::timeout(deadline + Duration::from_secs(2), silent.read(&mut byte)).await;
    assert!(
        matches!(ended, Ok(Ok(0) | Err(_))),
        "the silent socket outlived its deadline"
    );
    server.shutdown().await;
}

/// A socket that loses its seat while its read loop waits on a busy routing loop ends at once,
/// not once the loop takes an event again: a socket left open past its seat is one the bound
/// does not count.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_evicted_reader_parked_on_the_routing_loop_is_ended() {
    let (events_tx, mut unread) = mpsc::channel(1);
    let policy = Policy {
        sockets: NonZeroUsize::MIN,
        ..Policy::default()
    };
    let (mut server, port) = start_with(events_tx, policy).await;
    let mut first = connect_peer(port, 1 << 16).await;
    let Some(ClientEvent::Connected(_)) = unread.recv().await else {
        panic!("no Connected")
    };
    for i in 0..2 {
        let command = serde_json::json!({ "command": "getQueue", "i": i });
        first
            .send(WsMessage::Text(command.to_string().into()))
            .await
            .unwrap();
    }
    // The first command fills the channel, the next one parks the read task in its send.
    let t0 = std::time::Instant::now();
    while unread.is_empty() && t0.elapsed() < Duration::from_secs(5) {
        tokio::task::yield_now().await;
    }
    assert!(!unread.is_empty(), "no command reached the channel");

    let _second = connect_peer(port, 1 << 16).await;
    let (_write, read) = first.split();
    let heard = tokio::time::timeout(Duration::from_secs(3), hear_to_the_end(read)).await;
    assert!(heard.is_ok(), "the socket that lost its seat stayed open");
    drop(unread);
    server.shutdown().await;
}

/// A message over the frame cap ends its socket before anything is parsed or handed on: the
/// routing loop hears the socket gone, never the message.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_message_over_the_frame_cap_ends_its_socket_unheard() {
    let (events_tx, mut events) = mpsc::channel(64);
    let cap = 1024;
    let policy = Policy {
        frame_cap: cap,
        ..Policy::default()
    };
    let (mut server, port) = start_with(events_tx, policy).await;
    let mut peer = connect_peer(port, 1 << 16).await;
    let ClientEvent::Connected(id) = next_event(&mut events).await else {
        panic!("no Connected")
    };
    let fits = serde_json::json!({ "command": "getQueue" });
    peer.send(WsMessage::Text(fits.to_string().into()))
        .await
        .unwrap();
    assert!(
        matches!(next_event(&mut events).await, ClientEvent::Message { socket_id, .. } if socket_id == id),
        "a message under the cap was not heard"
    );

    let over = serde_json::json!({ "command": "getQueue", "pad": "x".repeat(cap) });
    let _ = peer.send(WsMessage::Text(over.to_string().into())).await;
    assert!(
        matches!(next_event(&mut events).await, ClientEvent::Disconnected(gone) if gone == id),
        "the socket outlived a message over the cap"
    );
    server.shutdown().await;
}

/// A command the routing loop holds keeps its share of the inbound budget: the next one waits
/// unparsed, however much room the channel has.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_parked_on_the_inbound_budget_waits_unparsed() {
    let (events_tx, mut events) = mpsc::channel(64);
    let cap = 1024;
    let policy = Policy {
        frame_cap: cap,
        inbound_budget: cap,
        ..Policy::default()
    };
    let (mut server, port) = start_with(events_tx, policy).await;
    let mut peer = connect_peer(port, 1 << 16).await;
    let ClientEvent::Connected(_) = next_event(&mut events).await else {
        panic!("no Connected")
    };
    for i in 0..2 {
        let command =
            serde_json::json!({ "command": "getQueue", "i": i, "pad": "x".repeat(cap / 2) });
        peer.send(WsMessage::Text(command.to_string().into()))
            .await
            .unwrap();
    }
    let held = next_event(&mut events).await;
    assert!(
        matches!(held, ClientEvent::Message { .. }),
        "the first command was not heard"
    );
    assert!(
        tokio::time::timeout(Duration::from_millis(300), events.recv())
            .await
            .is_err(),
        "a second command came through while the first held the budget"
    );

    // The peer reads on, answering the server's Close as a phone would.
    let (_write, read) = peer.split();
    let _heard = tokio::spawn(hear_to_the_end(read));
    server.shutdown().await;
}
