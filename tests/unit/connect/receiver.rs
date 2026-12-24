//! Tests for the receiver's routing task and its teardown in `src/connect/receiver/mod.rs`,
//! attached by `#[path]`. They drive the real `routing_loop` and `ConnectReceiver::shutdown`
//! over a server whose client sockets are channels the test reads.

use super::*;
use std::time::Instant;
use tokio_tungstenite::tungstenite::Message as WsMessage;

/// A queue server that accepts, reads what it is sent (a TLS ClientHello) and never answers.
/// Reports each accepted connection, and the instant each one is closed by the client.
struct Stall {
    port: u16,
    accepted: std::sync::mpsc::Receiver<()>,
    closed: std::sync::mpsc::Receiver<Instant>,
}

fn stall_server() -> Stall {
    let listener = std::net::TcpListener::bind(("127.0.0.1", 0)).unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, accepted) = std::sync::mpsc::channel();
    let (closed_tx, closed) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        for stream in listener.incoming() {
            let Ok(mut stream) = stream else { continue };
            let _ = accepted_tx.send(());
            let closed_tx = closed_tx.clone();
            std::thread::spawn(move || {
                let mut buf = [0u8; 4096];
                loop {
                    match std::io::Read::read(&mut stream, &mut buf) {
                        Ok(0) | Err(_) => {
                            let _ = closed_tx.send(Instant::now());
                            break;
                        }
                        Ok(_) => {}
                    }
                }
            });
        }
    });
    Stall {
        port,
        accepted,
        closed,
    }
}

/// Every message written to the wire within `within`, and whether the socket was closed.
async fn wire_within(
    wire: &mut mpsc::Receiver<WsMessage>,
    within: Duration,
) -> (Vec<WsMessage>, bool) {
    let mut heard = Vec::new();
    let deadline = tokio::time::Instant::now() + within;
    loop {
        match tokio::time::timeout_at(deadline, wire.recv()).await {
            Ok(Some(message)) => heard.push(message),
            Ok(None) => return (heard, true),
            Err(_) => return (heard, false),
        }
    }
}

/// A message's command, its request id appended when it carries one.
fn command_of(message: &serde_json::Value) -> String {
    let command = message["command"].as_str().unwrap_or("?");
    match message["requestId"].as_u64() {
        Some(rid) => format!("{command}#{rid}"),
        None => command.to_string(),
    }
}

/// Every command written to the wire within `within`, and whether the socket was closed. A frame
/// other than text is kept, by its debug form: no assertion on the commands lets one pass unseen.
async fn drain_wire(wire: &mut mpsc::Receiver<WsMessage>, within: Duration) -> (Vec<String>, bool) {
    let (heard, closed) = wire_within(wire, within).await;
    let commands = heard
        .into_iter()
        .map(|message| match message {
            WsMessage::Text(text) => command_of(&serde_json::from_str(&text).unwrap_or_default()),
            other => format!("{other:?}"),
        })
        .collect();
    (commands, closed)
}

/// Waits on a std channel without blocking the test's single runtime thread.
async fn recv_within<T>(rx: &std::sync::mpsc::Receiver<T>, within: Duration) -> Option<T> {
    let deadline = Instant::now() + within;
    loop {
        if let Ok(value) = rx.try_recv() {
            return Some(value);
        }
        if Instant::now() >= deadline {
            return None;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

fn load_cloud_queue(stall_port: u16, request_id: u64) -> serde_json::Value {
    serde_json::json!({
        "command": "loadCloudQueue",
        "requestId": request_id,
        "queueServerInfo": {
            "serverUrl": format!("https://api.tidal.com:{stall_port}/v1/queues"),
            "authInfo": { "headerAuth": "Bearer test" },
        },
        "queueInfo": {
            "queueId": "q-1",
            "repeatMode": "NONE",
            "shuffled": false,
            "maxAfterSize": 10,
            "maxBeforeSize": 10,
        },
    })
}

/// The receiver switched off while a phone's `loadCloudQueue` waits on a queue server that
/// never answers (the request is in its TLS handshake, under `HTTP_TIMEOUT_SECS`).
#[tokio::test]
async fn a_switch_off_during_a_stalled_queue_fetch_runs_the_epilogue_and_frees_the_port() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let stall = stall_server();
    let (server, listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, stalled_http(&stall)).unwrap();

    client_tx
        .send(ClientEvent::message(
            1,
            serde_json::json!({ "command": "startSession" }),
        ))
        .await
        .unwrap();
    let (before, _) = drain_wire(&mut wire, Duration::from_millis(500)).await;
    assert!(
        before.iter().any(|c| c == "notifySessionStarted"),
        "no session: {before:?}"
    );

    client_tx
        .send(ClientEvent::message(1, load_cloud_queue(stall.port, 7)))
        .await
        .unwrap();
    recv_within(&stall.accepted, Duration::from_secs(5))
        .await
        .expect("the queue fetch never reached the queue server");
    tokio::time::sleep(Duration::from_millis(200)).await;

    let started = Instant::now();
    let report = receiver.shutdown(SHUTDOWN_DEADLINE).await;
    let (after, closed) = drain_wire(&mut wire, Duration::from_secs(1)).await;
    let request_closed = recv_within(&stall.closed, Duration::from_secs(2))
        .await
        .map(|at| at.saturating_duration_since(started));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(listener.closed(), "the listener outlived the receiver");
    assert_eq!(
        report.graceful_completed,
        vec!["receiver-routing"],
        "the routing task did not reach its end: {report:?}"
    );
    assert!(
        after.iter().any(|c| c == "notifySessionEnded"),
        "the phone never heard the session end: {after:?}"
    );
    assert!(closed, "the phone's socket was never closed");
    assert!(
        request_closed.is_some(),
        "the stalled queue request outlived the receiver"
    );
}

/// The exit budget is shorter than the server's own flush (`SERVER_SHUTDOWN_DEADLINE` for a
/// stalled peer): the routing task is aborted inside its epilogue, in `WsServer::shutdown`.
#[tokio::test(start_paused = true)]
async fn an_abort_inside_the_epilogue_frees_the_port() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (server, listener, wire_never_read, filler) = WsServer::with_client_for_test(1, 1).await;
    // The wire takes one message; the writer parks on the second one.
    filler.try_send(WsMessage::Ping(vec![].into())).unwrap();
    filler.try_send(WsMessage::Ping(vec![].into())).unwrap();
    let (_client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, ConnectHttp::production()).unwrap();
    tokio::time::sleep(Duration::from_millis(100)).await;

    let report = receiver
        .shutdown(crate::connect::EXIT_SHUTDOWN_BUDGET)
        .await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Read nothing: a read would free the parked writer, as a phone that resumed reading.
    let writer_released = wire_never_read.sender_strong_count() == 0;
    assert!(
        listener.closed(),
        "the listener outlived the receiver ({report:?})"
    );
    assert!(
        writer_released,
        "the parked writer outlived the receiver, and the phone's socket with it ({report:?})"
    );
}

/// The receiver around a routing task that panics, holding `server`. No panic site is known in
/// the loop: the stand-in panics where the loop would.
fn receiver_whose_routing_panics(server: WsServer) -> ConnectReceiver {
    let tasks = Arc::new(TaskGroup::new());
    tasks
        .spawn("receiver-routing", async move {
            let _client_comm = ClientCommunicator::new(server);
            tokio::task::yield_now().await;
            panic!("routing loop crash");
        })
        .unwrap();
    ConnectReceiver {
        tasks,
        advertiser: None,
        cast: watch::channel(None).1,
        name_search: None,
    }
}

/// The receiver switched off with a session open and nothing in flight.
#[tokio::test(start_paused = true)]
async fn a_switch_off_with_a_session_open_tells_the_phone_before_closing() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (server, listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, ConnectHttp::production()).unwrap();
    client_tx
        .send(ClientEvent::message(
            1,
            serde_json::json!({ "command": "startSession" }),
        ))
        .await
        .unwrap();
    let (before, _) = drain_wire(&mut wire, Duration::from_millis(500)).await;
    assert!(
        before.iter().any(|c| c == "notifySessionStarted"),
        "no session: {before:?}"
    );
    let report = receiver.shutdown(SHUTDOWN_DEADLINE).await;
    let (after, closed) = drain_wire(&mut wire, Duration::from_secs(1)).await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        listener.closed(),
        "the listener outlived the receiver ({report:?})"
    );
    assert_eq!(
        after,
        vec!["notifySessionEnded".to_string()],
        "what the phone heard last"
    );
    assert!(closed, "the phone's socket was never closed");
}

/// A panic in the routing task while a phone has stopped reading, its writer parked in a send.
#[tokio::test(start_paused = true)]
async fn a_panic_with_a_peer_that_stopped_reading_releases_its_socket() {
    let (server, listener, wire, filler) = WsServer::with_client_for_test(1, 1).await;
    filler.try_send(WsMessage::Ping(vec![].into())).unwrap();
    filler.try_send(WsMessage::Ping(vec![].into())).unwrap();
    drop(filler);
    tokio::time::sleep(Duration::from_millis(100)).await;
    let mut receiver = receiver_whose_routing_panics(server);
    tokio::time::sleep(Duration::from_millis(300)).await;
    let report = receiver.shutdown(SHUTDOWN_DEADLINE).await;
    tokio::time::sleep(Duration::from_millis(500)).await;
    // Read nothing: a read would free the parked writer, as a phone that resumed reading.
    let writer_released = wire.sender_strong_count() == 0;
    assert!(
        listener.closed(),
        "the listener outlived the crash ({report:?})"
    );
    assert!(
        writer_released,
        "the parked writer outlived the crash, and the phone's socket with it ({report:?})"
    );
}

/// A phone that starts a session and closes before the loop takes either: queued behind the
/// command, the disconnect leaves neither a client nor a live session holding the socket, and the
/// switch-off that follows has no session to end.
#[tokio::test(start_paused = true)]
async fn a_command_taken_before_its_sockets_disconnect_leaves_nothing_of_the_socket() {
    use crate::connect::bridge::tests::{BRIDGE_TESTS, has_client};
    let _serialised = BRIDGE_TESTS.lock().await;
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    for event in [
        ClientEvent::Connected(1),
        ClientEvent::message(1, serde_json::json!({ "command": "startSession" })),
        ClientEvent::Disconnected(1),
    ] {
        client_tx.send(event).await.unwrap();
    }
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, ConnectHttp::production()).unwrap();

    let (before, _) = drain_wire(&mut wire, Duration::from_millis(500)).await;
    assert_eq!(before, vec!["notifySessionStarted".to_string()]);
    assert!(!has_client(), "the closed socket still counts as a client");

    receiver.shutdown(SHUTDOWN_DEADLINE).await;
    let (after, closed) = drain_wire(&mut wire, Duration::from_secs(1)).await;
    assert!(after.is_empty(), "a session outlived its socket: {after:?}");
    assert!(closed, "the socket was never closed");
}

/// Every text message written to the wire within `within`, whole.
async fn heard_on(
    wire: &mut mpsc::Receiver<WsMessage>,
    within: Duration,
) -> Vec<serde_json::Value> {
    let (heard, _) = wire_within(wire, within).await;
    heard
        .into_iter()
        .filter_map(|message| match message {
            WsMessage::Text(text) => Some(serde_json::from_str(&text).unwrap_or_default()),
            _ => None,
        })
        .collect()
}

/// A queue fetch's client, resolving to a server that never answers.
fn stalled_http(stall: &Stall) -> ConnectHttp {
    let service = crate::state::host_checked_builder(
        crate::state::service_class,
        "redirect left TIDAL's service hosts",
        crate::state::HopCap::Error,
    )
    .resolve("api.tidal.com", ([127, 0, 0, 1], stall.port).into())
    .build()
    .unwrap();
    ConnectHttp::new(service)
}

/// What a socket outside any session sends besides the session commands. The queue comes last:
/// its fetch never ends, and holds back whatever follows it.
fn an_outsiders_commands(stall_port: u16) -> Vec<serde_json::Value> {
    vec![
        serde_json::json!({ "command": "next", "requestId": 8 }),
        serde_json::json!({ "command": "setVolume", "requestId": 9, "level": 1.0 }),
        serde_json::json!({ "command": "setMute", "requestId": 10, "mute": true }),
        serde_json::json!({ "command": "play", "requestId": 11 }),
        serde_json::json!({ "command": "requestResources", "requestId": 12 }),
        load_cloud_queue(stall_port, 7),
    ]
}

#[tokio::test]
async fn a_socket_with_no_session_is_answered_nothing_and_fetches_no_queue() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let stall = stall_server();
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    client_tx.send(ClientEvent::Connected(1)).await.unwrap();
    for message in an_outsiders_commands(stall.port) {
        client_tx
            .send(ClientEvent::message(1, message))
            .await
            .unwrap();
    }
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, stalled_http(&stall)).unwrap();

    let heard = heard_on(&mut wire, Duration::from_millis(500)).await;
    let fetched = recv_within(&stall.accepted, Duration::from_millis(200)).await;
    receiver.shutdown(SHUTDOWN_DEADLINE).await;
    assert!(heard.is_empty(), "the socket was answered: {heard:?}");
    assert!(fetched.is_none(), "the socket's queue was fetched");
}

/// Socket 2 holds the live session; socket 1, the one the test reads, never joined it.
#[tokio::test]
async fn a_socket_outside_another_phones_session_is_answered_nothing() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let stall = stall_server();
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    let mut events = vec![
        ClientEvent::Connected(1),
        ClientEvent::Connected(2),
        ClientEvent::message(2, serde_json::json!({ "command": "startSession" })),
    ];
    events.extend(
        an_outsiders_commands(stall.port)
            .into_iter()
            .map(|message| ClientEvent::message(1, message)),
    );
    for event in events {
        client_tx.send(event).await.unwrap();
    }
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, stalled_http(&stall)).unwrap();

    let heard = heard_on(&mut wire, Duration::from_millis(500)).await;
    let fetched = recv_within(&stall.accepted, Duration::from_millis(200)).await;
    receiver.shutdown(SHUTDOWN_DEADLINE).await;
    assert!(heard.is_empty(), "the outsider was answered: {heard:?}");
    assert!(fetched.is_none(), "the outsider's queue was fetched");
}

#[tokio::test]
async fn a_command_right_behind_a_start_session_is_the_new_members() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let stall = stall_server();
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    for event in [
        ClientEvent::Connected(1),
        ClientEvent::message(1, serde_json::json!({ "command": "startSession" })),
        ClientEvent::message(1, serde_json::json!({ "command": "next", "requestId": 8 })),
        ClientEvent::message(1, load_cloud_queue(stall.port, 7)),
    ] {
        client_tx.send(event).await.unwrap();
    }
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, stalled_http(&stall)).unwrap();

    let heard = heard_on(&mut wire, Duration::from_millis(500)).await;
    let fetched = recv_within(&stall.accepted, Duration::from_secs(5)).await;
    receiver.shutdown(SHUTDOWN_DEADLINE).await;
    // Only the step's answer is read: the session's start is told first, and the queue fetch
    // that never ends answers nothing.
    let answers: Vec<String> = heard
        .iter()
        .filter(|m| m["command"] == "notifyRequestResult")
        .map(|m| format!("{}:{}", m["requestId"], m["resultCode"]))
        .collect();
    assert_eq!(
        answers,
        vec!["8:1002".to_string()],
        "the step is a member's, refused for want of a queue: {heard:?}"
    );
    assert!(fetched.is_some(), "the member's queue was never fetched");
}

/// A session suspended by its phone's own `endSession` admits nobody, its phone included, until
/// a `resumeSession` names it. The end closes the socket it came on; the phone resumes on a
/// new one (socket 2), as a controller that dials again does.
#[tokio::test(start_paused = true)]
async fn a_suspended_session_takes_its_phones_commands_again_once_resumed() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let mut wire_2 = server.add_client_for_test(2, 64).await;
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, ConnectHttp::production()).unwrap();
    let send = |socket_id: u32, message: serde_json::Value| {
        let client_tx = client_tx.clone();
        async move {
            client_tx
                .send(ClientEvent::message(socket_id, message))
                .await
                .unwrap();
        }
    };
    client_tx.send(ClientEvent::Connected(1)).await.unwrap();
    client_tx.send(ClientEvent::Connected(2)).await.unwrap();
    send(1, serde_json::json!({ "command": "startSession" })).await;
    let started = heard_on(&mut wire, Duration::from_millis(500)).await;
    let id = started[0]["sessionId"].clone();

    send(
        1,
        serde_json::json!({ "command": "endSession", "sessionId": id, "stopCasting": false }),
    )
    .await;
    send(1, serde_json::json!({ "command": "next", "requestId": 8 })).await;
    let suspended = heard_on(&mut wire, Duration::from_millis(500)).await;
    send(
        2,
        serde_json::json!({ "command": "resumeSession", "sessionId": id }),
    )
    .await;
    send(2, serde_json::json!({ "command": "next", "requestId": 9 })).await;
    let resumed = heard_on(&mut wire_2, Duration::from_millis(500)).await;
    receiver.shutdown(SHUTDOWN_DEADLINE).await;

    let commands =
        |heard: &[serde_json::Value]| -> Vec<String> { heard.iter().map(command_of).collect() };
    assert_eq!(commands(&suspended), vec!["notifySessionEnded"]);
    assert_eq!(
        commands(&resumed),
        vec!["notifySessionResumed", "notifyRequestResult#9"]
    );
}

/// Another phone can have taken over since the page showed the cast it asks to end.
#[tokio::test(start_paused = true)]
async fn an_end_asked_from_this_pc_reaches_the_cast_it_names_alone() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let mut pair = two_sockets(ConnectHttp::production()).await;
    crate::connect::bridge::set_active(Some(pair._bridge_tx.clone()));
    pair.phone_starts_a_session().await;
    let shown = pair.receiver.cast().expect("no cast shown");

    assert!(crate::connect::bridge::route_end_cast(shown.id - 1));
    let spared = heard_on(&mut pair.phone, Duration::from_millis(500)).await;
    assert!(crate::connect::bridge::route_end_cast(shown.id));
    let ended = heard_on(&mut pair.phone, Duration::from_millis(500)).await;
    crate::connect::bridge::set_active(None);
    pair.receiver.shutdown(SHUTDOWN_DEADLINE).await;

    assert!(spared.is_empty(), "ended by another cast's id: {spared:?}");
    assert_eq!(command_of(&ended[0]), "notifySessionEnded");
}

/// What a receiver of two connected sockets hands a test: both wires, and the senders that keep
/// the receiver and its bridge alive.
struct Pair {
    receiver: ConnectReceiver,
    events: mpsc::Sender<ClientEvent>,
    phone: mpsc::Receiver<WsMessage>,
    other: mpsc::Receiver<WsMessage>,
    _bridge_tx: BridgeTx,
}

/// Sockets 1 and 2, both connected, the test reading what each is written. Neither has a session.
async fn two_sockets(http: ConnectHttp) -> Pair {
    let (server, _listener, phone, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let other = server.add_client_for_test(2, 64).await;
    let (events, client_rx) = mpsc::channel::<ClientEvent>(128);
    events.send(ClientEvent::Connected(1)).await.unwrap();
    events.send(ClientEvent::Connected(2)).await.unwrap();
    let (receiver, _bridge_tx) = ConnectReceiver::launch(server, client_rx, http).unwrap();
    Pair {
        receiver,
        events,
        phone,
        other,
        _bridge_tx,
    }
}

impl Pair {
    async fn say(&self, socket_id: u32, message: serde_json::Value) {
        self.events
            .send(ClientEvent::message(socket_id, message))
            .await
            .unwrap();
    }

    /// Socket 1 starts a session and says what its id is.
    async fn phone_starts_a_session(&mut self) -> serde_json::Value {
        self.say(1, serde_json::json!({ "command": "startSession" }))
            .await;
        let started = heard_on(&mut self.phone, Duration::from_millis(500)).await;
        started[0]["sessionId"].clone()
    }
}

#[tokio::test(start_paused = true)]
async fn a_suspension_is_told_to_the_phone_and_to_no_other_socket() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let mut pair = two_sockets(ConnectHttp::production()).await;
    let id = pair.phone_starts_a_session().await;

    pair.say(
        1,
        serde_json::json!({ "command": "endSession", "sessionId": id, "stopCasting": false }),
    )
    .await;
    let phone = heard_on(&mut pair.phone, Duration::from_millis(500)).await;
    let outsider = heard_on(&mut pair.other, Duration::from_millis(500)).await;
    pair.receiver.shutdown(SHUTDOWN_DEADLINE).await;

    assert_eq!(
        phone,
        vec![serde_json::json!({
            "command": "notifySessionEnded",
            "sessionId": id,
            "suspended": true,
        })]
    );
    assert!(
        outsider.is_empty(),
        "a socket outside the session heard the id that resumes it: {outsider:?}"
    );
}

/// The id a socket outside the session could have heard, or one it makes up: whichever it has.
fn an_id_for(outsider: &[serde_json::Value]) -> serde_json::Value {
    outsider
        .iter()
        .find(|m| m["command"] == "notifySessionEnded")
        .map(|m| m["sessionId"].clone())
        .unwrap_or_else(|| serde_json::json!("00000000-0000-4000-8000-000000000000"))
}

#[tokio::test]
async fn an_outsider_cannot_take_over_the_session_a_phone_suspended() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let stall = stall_server();
    let mut pair = two_sockets(stalled_http(&stall)).await;
    let id = pair.phone_starts_a_session().await;
    pair.say(
        1,
        serde_json::json!({ "command": "endSession", "sessionId": id, "stopCasting": false }),
    )
    .await;
    let overheard = heard_on(&mut pair.other, Duration::from_millis(500)).await;

    pair.say(
        2,
        serde_json::json!({ "command": "resumeSession", "sessionId": an_id_for(&overheard) }),
    )
    .await;
    pair.say(2, load_cloud_queue(stall.port, 8)).await;
    let answered = heard_on(&mut pair.other, Duration::from_millis(500)).await;
    let fetched = recv_within(&stall.accepted, Duration::from_millis(500)).await;
    pair.receiver.shutdown(SHUTDOWN_DEADLINE).await;

    assert!(
        !answered
            .iter()
            .any(|m| m["command"] == "notifySessionResumed"),
        "the outsider resumed the phone's session: {answered:?}"
    );
    assert!(
        fetched.is_none(),
        "the outsider drove the cast: its queue was fetched"
    );
}

#[tokio::test(start_paused = true)]
async fn what_the_session_says_of_its_queue_is_heard_by_its_phones_only() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let mut pair = two_sockets(ConnectHttp::production()).await;
    pair.phone_starts_a_session().await;

    pair.say(1, refused_queue_load(8)).await;
    let phone: Vec<String> = heard_on(&mut pair.phone, Duration::from_millis(500))
        .await
        .iter()
        .map(command_of)
        .collect();
    let outsider = heard_on(&mut pair.other, Duration::from_millis(500)).await;
    pair.receiver.shutdown(SHUTDOWN_DEADLINE).await;

    assert_eq!(
        phone,
        vec!["notifyRequestResult#8", "notifyQueueServerError"]
    );
    assert!(
        outsider.is_empty(),
        "a socket outside the session heard its queue: {outsider:?}"
    );
}

/// A `loadCloudQueue` whose queue server is refused before any fetch (not https): its refusal goes
/// to the session's phones, a message on the session's queue that costs no network.
fn refused_queue_load(request_id: u64) -> serde_json::Value {
    serde_json::json!({
        "command": "loadCloudQueue",
        "requestId": request_id,
        "queueServerInfo": { "serverUrl": "http://api.tidal.com/v1/queues" },
        "queueInfo": {
            "queueId": "q-1",
            "repeatMode": "NONE",
            "shuffled": false,
            "maxAfterSize": 10,
            "maxBeforeSize": 10,
        },
    })
}

/// The commands of the first `count` text messages written to the wire, fewer if it closes or
/// the hang guard runs out first.
async fn first_heard(wire: &mut mpsc::Receiver<WsMessage>, count: usize) -> Vec<String> {
    let mut heard = Vec::new();
    let _ = tokio::time::timeout(crate::state::HANG_GUARD, async {
        while heard.len() < count {
            match wire.recv().await {
                Some(WsMessage::Text(text)) => {
                    heard.push(command_of(&serde_json::from_str(&text).unwrap_or_default()));
                }
                Some(_) => {}
                None => return,
            }
        }
    })
    .await;
    heard
}

/// Whether the socket closes with nothing more written to it, within the hang guard.
async fn closes_next(wire: &mut mpsc::Receiver<WsMessage>) -> bool {
    tokio::time::timeout(crate::state::HANG_GUARD, wire.recv())
        .await
        .is_ok_and(|message| message.is_none())
}

/// Socket 2 replaces the session socket 1 started and loaded a queue on. What the old
/// session says stays with its phone, which hears it is over and is closed. Socket 2 hears its
/// own session only.
#[tokio::test(start_paused = true)]
async fn a_replaced_sessions_phone_is_told_and_closed_and_the_new_one_hears_nothing_of_it() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (server, _listener, mut wire, filler) = WsServer::with_client_for_test(1, 64).await;
    drop(filler);
    let mut wire_2 = server.add_client_for_test(2, 64).await;
    let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);
    for event in [
        ClientEvent::Connected(1),
        ClientEvent::Connected(2),
        ClientEvent::message(1, serde_json::json!({ "command": "startSession" })),
        ClientEvent::message(1, refused_queue_load(5)),
        ClientEvent::message(2, serde_json::json!({ "command": "startSession" })),
        ClientEvent::message(2, serde_json::json!({ "command": "play", "requestId": 9 })),
    ] {
        client_tx.send(event).await.unwrap();
    }
    let (mut receiver, _bridge_tx) =
        ConnectReceiver::launch(server, client_rx, ConnectHttp::production()).unwrap();

    let phone = first_heard(&mut wire, 4).await;
    let phone_closed = closes_next(&mut wire).await;
    let other = first_heard(&mut wire_2, 2).await;
    receiver.shutdown(SHUTDOWN_DEADLINE).await;

    assert_eq!(
        phone,
        vec![
            "notifySessionStarted",
            "notifyRequestResult#5",
            "notifyQueueServerError",
            "notifySessionEnded",
        ]
    );
    assert!(phone_closed, "the replaced session's phone stayed open");
    assert_eq!(other, vec!["notifySessionStarted", "notifyRequestResult#9"]);
}

fn cast_load(load_id: u64) -> crate::player::ipc::CastLoad {
    crate::player::ipc::CastLoad {
        product_id: "120002099".to_string(),
        load_id,
        act: None,
    }
}

/// A load the loop took but never served went unanswered when the receiver stopped: the SDK
/// waits on every load with no timeout, and the page stayed stuck without a word.
#[tokio::test]
async fn a_load_left_in_the_channel_is_owed_its_answer_when_the_receiver_stops() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (tx, mut rx) = crate::connect::bridge::channel();
    crate::connect::bridge::set_active(Some(tx));
    assert!(crate::connect::bridge::route_load(cast_load(41)));
    assert!(crate::connect::bridge::route_load(cast_load(42)));

    let owed = unserved_loads(&mut rx.events);
    let taken_after = crate::connect::bridge::route_load(cast_load(43));
    crate::connect::bridge::set_active(None);

    assert_eq!(owed, [41, 42]);
    assert!(
        !taken_after,
        "a load taken after the drain would never be answered"
    );
}
