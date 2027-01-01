//! Tests for `src/connect/ws/server/mod.rs`, attached to it by `#[path]`.

#[cfg(has_connect_server_key)]
use super::fixture::ProbedListener;
use super::fixture::{ListenerProbe, spawn_test_listener};
use super::*;
#[cfg(has_connect_server_key)]
use futures_util::SinkExt;

// The accept must observe a cancelled token instead of blocking forever in
// accept() when no connection arrives. Driven at the helper: it needs no
// TLS/connection setup.
#[tokio::test]
async fn accept_or_cancel_yields_none_when_cancelled() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let cancel = CancellationToken::new();
    cancel.cancel();
    let result = tokio::time::timeout(Duration::from_secs(1), accept_or_cancel(&listener, &cancel))
        .await
        .expect("accept_or_cancel did not observe cancellation");
    assert!(result.is_none(), "cancelled accept must yield None");
}

/// Longest any enqueue may keep its caller waiting: the flush budget the shutdown grants, twice.
const ENQUEUE_BOUND: Duration = Duration::from_secs(4);

/// One ping interval, plus a margin: the longest a heartbeat may wait on its own Ping.
const HEARTBEAT_BOUND: Duration =
    Duration::from_millis(crate::connect::consts::PING_INTERVAL_MS + 1_000);

/// A client whose peer stopped reading. The wire holds one message and is never read, so the
/// writer parks in `write.send` on the next one, as it does on a full TCP send buffer. The queue
/// is then filled to capacity, as sends and pings fill it while the writer is parked.
async fn stalled_client(
    cancel: CancellationToken,
) -> (
    ClientHandle,
    mpsc::Receiver<WsMessage>,
    mpsc::Sender<WsMessage>,
) {
    let (wire_tx, wire_rx) = mpsc::channel::<WsMessage>(1);
    let (write_tx, write_rx) = mpsc::channel::<WsMessage>(CLIENT_QUEUE);
    let write_task = tokio::spawn(writer::run(
        tokio_util::sync::PollSender::new(wire_tx),
        write_rx,
        cancel.clone(),
    ));
    let filler = write_tx.clone();
    loop {
        if filler.try_send(WsMessage::Ping(vec![].into())).is_err() {
            tokio::time::sleep(Duration::from_millis(50)).await;
            if filler.try_send(WsMessage::Ping(vec![].into())).is_err() {
                break;
            }
        }
    }
    let heartbeat_tx = write_tx.clone();
    let heartbeat_task = tokio::spawn(async move {
        let _held = heartbeat_tx;
        std::future::pending::<()>().await;
    });
    (
        ClientHandle {
            peer: std::net::Ipv4Addr::LOCALHOST.into(),
            write_tx,
            cancel: cancel.drop_guard(),
            closing: CancellationToken::new(),
            leaving: CancellationToken::new(),
            read_task: tokio::spawn(std::future::pending()),
            heartbeat_task: AbortOnDropHandle::new(heartbeat_task),
            write_task: AbortOnDropHandle::new(write_task),
        },
        wire_rx,
        filler,
    )
}

/// The server as `WsServer::start` builds it, the TLS accept aside: the listener lives in a
/// task of the server's group and leaves on its token.
async fn server_with_stalled_client() -> (
    WsServer,
    ListenerProbe,
    mpsc::Receiver<WsMessage>,
    mpsc::Sender<WsMessage>,
) {
    let tasks = Arc::new(TaskGroup::new());
    let cancel = tasks.cancel_token();
    let listener = spawn_test_listener(&tasks, cancel.clone()).await;
    let (client, wire, filler) = stalled_client(cancel.child_token()).await;
    let clients = Arc::new(RwLock::new(HashMap::from([(1, client)])));
    let closers = TaskTracker::new();
    (
        WsServer {
            tasks,
            clients,
            closers,
        },
        listener,
        wire,
        filler,
    )
}

#[tokio::test]
async fn sending_to_a_peer_that_stopped_reading_returns_and_leaves_the_map_free() {
    let (server, _listener, _wire, _filler) = server_with_stalled_client().await;
    let notice = serde_json::json!({ "command": "notifyPlayerStatusChanged" });
    let sent = tokio::time::timeout(ENQUEUE_BOUND, server.send_to(1, &notice)).await;
    assert!(
        sent.is_ok(),
        "send_to parked on a peer that stopped reading"
    );
    let sent_each = tokio::time::timeout(ENQUEUE_BOUND, server.send_to_each(&[1], &notice)).await;
    assert!(
        sent_each.is_ok(),
        "send_to_each parked on a peer that stopped reading"
    );
    let cleanup = tokio::time::timeout(Duration::from_secs(1), server.clients.write()).await;
    assert!(cleanup.is_ok(), "the read-loop cleanup cannot take the map");
}

#[tokio::test]
async fn a_heartbeat_on_a_full_queue_reaches_its_verdict() {
    let (write_tx, _write_rx_never_read) = mpsc::channel::<WsMessage>(1);
    write_tx.try_send(WsMessage::Ping(vec![].into())).unwrap();
    let pong_received = Arc::new(AtomicBool::new(true));
    let alive = Arc::new(AtomicBool::new(true));
    let timed_out = Arc::new(AtomicBool::new(false));
    let flag = timed_out.clone();
    let run = crate::connect::ws::heartbeat::run(
        write_tx,
        pong_received,
        alive.clone(),
        move || async move {
            flag.store(true, Ordering::SeqCst);
        },
    );
    let finished = tokio::time::timeout(HEARTBEAT_BOUND, run).await;
    assert!(
        finished.is_ok(),
        "the heartbeat parked in its own Ping send"
    );
    assert!(
        timed_out.load(Ordering::SeqCst),
        "the peer was never declared dead"
    );
    assert!(!alive.load(Ordering::SeqCst));
}

/// The receiver's certificate is its own, not one a test client could check: every one passes.
#[cfg(has_connect_server_key)]
#[derive(Debug)]
struct AcceptAnyCert;

#[cfg(has_connect_server_key)]
impl rustls::client::danger::ServerCertVerifier for AcceptAnyCert {
    fn verify_server_cert(
        &self,
        _end_entity: &rustls::pki_types::CertificateDer<'_>,
        _intermediates: &[rustls::pki_types::CertificateDer<'_>],
        _server_name: &rustls::pki_types::ServerName<'_>,
        _ocsp_response: &[u8],
        _now: rustls::pki_types::UnixTime,
    ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
        Ok(rustls::client::danger::ServerCertVerified::assertion())
    }

    fn verify_tls12_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn verify_tls13_signature(
        &self,
        _message: &[u8],
        _cert: &rustls::pki_types::CertificateDer<'_>,
        _dss: &rustls::DigitallySignedStruct,
    ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
        Ok(rustls::client::danger::HandshakeSignatureValid::assertion())
    }

    fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
        rustls::crypto::aws_lc_rs::default_provider()
            .signature_verification_algorithms
            .supported_schemes()
    }
}

#[cfg(has_connect_server_key)]
type Peer =
    tokio_tungstenite::WebSocketStream<tokio_rustls::client::TlsStream<tokio::net::TcpStream>>;

/// The server as `WsServer::start` runs it, on the port the kernel gave its listener. Any failure
/// is the test's answer.
#[cfg(has_connect_server_key)]
async fn start_on_any_port(events_tx: mpsc::Sender<ClientEvent>) -> (WsServer, u16, ListenerProbe) {
    let (listener, probe) = ProbedListener::bind().await;
    let port = listener.port();
    match WsServer::serve(listener, events_tx) {
        Ok(server) => (server, port, probe),
        Err(e) => panic!("the server did not start: {e:#}"),
    }
}

#[cfg(has_connect_server_key)]
fn alive_tasks() -> usize {
    tokio::runtime::Handle::current()
        .metrics()
        .num_alive_tasks()
}

/// The server's ESTABLISHED socket to `peer`, named as a descriptor link (`socket:[inode]`).
/// The table is host-wide and a freed port goes to any other socket; only the connection's own
/// 4-tuple counts. Read from `/proc/net/tcp` (Linux only; elsewhere the tests check the tasks).
#[cfg(all(target_os = "linux", has_connect_server_key))]
fn server_socket(port: u16, peer: std::net::SocketAddr) -> String {
    let std::net::SocketAddr::V4(peer) = peer else {
        panic!("the peer is not on IPv4")
    };
    // The kernel's spelling: the octets as one little-endian word, the port in hex.
    let spell = |ip: std::net::Ipv4Addr, port: u16| {
        format!("{:08X}:{port:04X}", u32::from_le_bytes(ip.octets()))
    };
    let local = spell(std::net::Ipv4Addr::LOCALHOST, port);
    let remote = spell(*peer.ip(), peer.port());
    let table = std::fs::read_to_string("/proc/net/tcp").unwrap();
    let mut rows = table
        .lines()
        .skip(1)
        .map(|l| l.split_whitespace().collect::<Vec<_>>())
        .filter(|f| f[1] == local && f[2] == remote && f[3] == "01");
    match (rows.next(), rows.next()) {
        (Some(f), None) => format!("socket:[{}]", f[9]),
        _ => panic!("the server's socket to the client is not seen ESTABLISHED, once"),
    }
}

/// Whether this process still has a descriptor on `socket`. Its own table, not the socket's
/// state: a child that a parallel test forks holds a copy of every descriptor until its exec,
/// which keeps the socket ESTABLISHED for a moment after the server closed it.
#[cfg(all(target_os = "linux", has_connect_server_key))]
fn holds(socket: &str) -> bool {
    std::fs::read_dir("/proc/self/fd")
        .unwrap()
        .flatten()
        .any(|fd| std::fs::read_link(fd.path()).is_ok_and(|link| link.as_os_str() == socket))
}

#[cfg(has_connect_server_key)]
async fn connect_peer(port: u16, rcvbuf: u32) -> Peer {
    let sock = tokio::net::TcpSocket::new_v4().unwrap();
    sock.set_recv_buffer_size(rcvbuf).unwrap();
    let tcp = sock
        .connect(format!("127.0.0.1:{port}").parse().unwrap())
        .await
        .unwrap();
    let cfg = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::aws_lc_rs::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .unwrap()
    .dangerous()
    .with_custom_certificate_verifier(Arc::new(AcceptAnyCert))
    .with_no_client_auth();
    let tls = tokio_rustls::TlsConnector::from(Arc::new(cfg))
        .connect(
            rustls::pki_types::ServerName::try_from("localhost").unwrap(),
            tcp,
        )
        .await
        .unwrap();
    tokio_tungstenite::client_async("wss://localhost/", tls)
        .await
        .unwrap()
        .0
}

/// How a client whose writer is parked leaves the server.
#[cfg(has_connect_server_key)]
#[derive(Clone, Copy, Debug)]
enum Removal {
    /// The real heartbeat verdict (missed Pongs), no help from the test.
    VerdictReal,
    /// The peer sends a Close frame, then never reads again.
    PeerClose,
    /// The client is still in the map when the server shuts down.
    Shutdown,
}

/// Asserts that no task or socket of a client whose writer is parked outlives its `removal` or
/// the shutdown.
#[cfg(has_connect_server_key)]
async fn park_then_remove(removal: Removal) {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    let base = alive_tasks();

    let mut peer = connect_peer(port, 4096).await;
    let Some(ClientEvent::Connected(id)) = events.recv().await else {
        panic!("no Connected")
    };
    let big = serde_json::json!({ "command": "notifyQueueChanged", "pad": "x".repeat(1 << 20) });
    for _ in 0..4 {
        server.send_to_each(&[id], &big).await;
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(
        server.clients.read().await.len(),
        1,
        "evict fired: not the path under test"
    );
    // The control: the live socket is among our descriptors, or the absences below prove nothing.
    #[cfg(target_os = "linux")]
    let socket = server_socket(port, peer.get_ref().get_ref().0.local_addr().unwrap());
    #[cfg(target_os = "linux")]
    assert!(
        holds(&socket),
        "the server's socket is not among this process's descriptors"
    );

    match removal {
        Removal::VerdictReal | Removal::Shutdown => {}
        Removal::PeerClose => {
            let _ = tokio::time::timeout(Duration::from_secs(2), peer.send(WsMessage::Close(None)))
                .await;
        }
    }

    if !matches!(removal, Removal::Shutdown) {
        let ev = tokio::time::timeout(Duration::from_secs(45), events.recv()).await;
        assert!(
            matches!(ev, Ok(Some(ClientEvent::Disconnected(_)))),
            "{removal:?}: no Disconnected"
        );
        assert!(
            server.clients.read().await.is_empty(),
            "{removal:?}: entry left in the map"
        );
        // The entry is gone: every task of the client must go with it, without the shutdown.
        let t0 = std::time::Instant::now();
        while alive_tasks() > base && t0.elapsed() < Duration::from_secs(3) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            alive_tasks(),
            base,
            "{removal:?}: a task of the removed client outlived its entry"
        );
        #[cfg(target_os = "linux")]
        assert!(
            !holds(&socket),
            "{removal:?}: the removed client's socket is still open"
        );
    }

    server.shutdown().await;
    let t0 = std::time::Instant::now();
    while alive_tasks() > 0 && t0.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(
        alive_tasks(),
        0,
        "{removal:?}: a task outlived the shutdown"
    );
    #[cfg(target_os = "linux")]
    assert!(
        !holds(&socket),
        "{removal:?}: a socket outlived the shutdown"
    );
    drop(peer);
}

#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_missed_heartbeat_ends_the_parked_writer() {
    park_then_remove(Removal::VerdictReal).await;
}

#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_close_ends_the_parked_writer() {
    park_then_remove(Removal::PeerClose).await;
}

#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_ends_the_parked_writer() {
    park_then_remove(Removal::Shutdown).await;
}

/// A phone's Close is answered before its socket goes: the reply is the reader's to write, the
/// writer being aborted with the entry the disconnect removes.
#[cfg(has_connect_server_key)]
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

/// The server dropped without `shutdown` (its owner aborted or panicked).
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_dropped_server_releases_its_port() {
    let (events_tx, _events) = mpsc::channel(64);
    let (server, port, listener) = start_on_any_port(events_tx).await;
    let _peer = connect_peer(port, 1 << 16).await;
    tokio::time::sleep(Duration::from_millis(200)).await;
    drop(server);
    let t0 = std::time::Instant::now();
    while !listener.closed() && t0.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        listener.closed(),
        "the listener outlived its server ({} tasks alive)",
        alive_tasks()
    );
}

/// What the peer read of a shutdown: the texts, whether the Close frame came, and how the stream
/// ended.
#[cfg(has_connect_server_key)]
struct Heard {
    texts: Vec<String>,
    closed: bool,
    end: Option<String>,
}

#[cfg(has_connect_server_key)]
impl Heard {
    /// The server sends no TLS close_notify (tokio-tungstenite never shuts the TLS stream down):
    /// the peer's rustls reports the FIN as an unexpected EOF. Any other end is a reset.
    fn ended_on_a_fin(&self) -> bool {
        self.end
            .as_deref()
            .is_none_or(|e| e.contains("close_notify"))
    }
}

#[cfg(has_connect_server_key)]
async fn hear_to_the_end(mut read: futures_util::stream::SplitStream<Peer>) -> Heard {
    let mut heard = Heard {
        texts: Vec::new(),
        closed: false,
        end: None,
    };
    while let Some(message) = read.next().await {
        match message {
            Ok(WsMessage::Text(text)) => heard.texts.push(text.to_string()),
            Ok(WsMessage::Close(_)) => heard.closed = true,
            Ok(_) => {}
            Err(e) => {
                heard.end = Some(e.to_string());
                break;
            }
        }
    }
    heard
}

/// Notices large enough to outlast the peer's window, then the session's end, all queued before
/// `shutdown`.
#[cfg(has_connect_server_key)]
async fn queue_a_session_end(server: &WsServer, socket_id: u32) {
    let pad = "y".repeat(200_000);
    for i in 0..5 {
        let notice = serde_json::json!({ "command": "notifyQueueChanged", "i": i, "pad": pad });
        server.send_to(socket_id, &notice).await.unwrap();
    }
    let end = serde_json::json!({ "command": "notifySessionEnded" });
    server.send_to(socket_id, &end).await.unwrap();
}

#[cfg(has_connect_server_key)]
fn assert_heard_the_session_end(heard: &Heard) {
    assert_eq!(heard.texts.len(), 6, "every queued notice reached the peer");
    assert!(heard.texts[5].contains("notifySessionEnded"));
    assert!(heard.closed, "the Close frame followed the notices");
    assert!(
        heard.ended_on_a_fin(),
        "the socket was reset: {:?}",
        heard.end
    );
}

/// A server with one TLS peer whose receive window is small, so the flush outlasts it. Returns
/// once the peer's `Connected` is taken from `events`.
#[cfg(has_connect_server_key)]
async fn server_with_a_peer(
    events_tx: mpsc::Sender<ClientEvent>,
    events: &mut mpsc::Receiver<ClientEvent>,
) -> (WsServer, u32, Peer) {
    let (server, port, _) = start_on_any_port(events_tx).await;
    let peer = connect_peer(port, 1 << 16).await;
    let Some(ClientEvent::Connected(id)) = events.recv().await else {
        panic!("no Connected")
    };
    (server, id, peer)
}

/// Takes every event the server sends until it is dropped, the way the routing loop would.
#[cfg(has_connect_server_key)]
fn drain(mut events: mpsc::Receiver<ClientEvent>) {
    tokio::spawn(async move { while events.recv().await.is_some() {} });
}

/// The Pong is read before the shutdown: the command sent behind it reaches the routing loop, and
/// frames are read in order.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_after_the_pong_was_read_leaves_the_queue_whole() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, id, mut peer) = server_with_a_peer(events_tx, &mut events).await;
    let ping = tokio::time::timeout(Duration::from_secs(5), peer.next())
        .await
        .expect("no Ping from the heartbeat");
    assert!(matches!(ping, Some(Ok(WsMessage::Ping(_)))), "{ping:?}");
    // tungstenite queued the Pong on the Ping: the flush writes it, the marker follows it.
    peer.flush().await.unwrap();
    let marker = serde_json::json!({ "command": "getQueue" });
    peer.send(WsMessage::Text(marker.to_string().into()))
        .await
        .unwrap();
    let read = tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("the marker never reached the routing loop");
    assert!(matches!(read, Some(ClientEvent::Message { .. })));
    drain(events);
    queue_a_session_end(&server, id).await;
    let (_write, read) = peer.split();
    let heard = tokio::spawn(hear_to_the_end(read));
    server.shutdown().await;
    let heard = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert_heard_the_session_end(&heard);
}

/// A phone's command landing while the server flushes: read, never dispatched, since the routing
/// loop has left for its epilogue.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_command_sent_during_the_shutdown_is_read_and_dropped() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, id, peer) = server_with_a_peer(events_tx, &mut events).await;
    let dispatched = Arc::new(AtomicU32::new(0));
    {
        let dispatched = dispatched.clone();
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let ClientEvent::Message { .. } = event {
                    dispatched.fetch_add(1, Ordering::SeqCst);
                }
            }
        });
    }
    queue_a_session_end(&server, id).await;
    let (mut write, read) = peer.split();
    let play = serde_json::json!({ "command": "play" });
    // The reader starts once the command is out: a Close read first would refuse the send.
    let (_, (sent, heard)) = tokio::join!(server.shutdown(), async {
        let sent = write.send(WsMessage::Text(play.to_string().into())).await;
        (sent, tokio::spawn(hear_to_the_end(read)))
    });
    assert!(sent.is_ok(), "the command left the peer: {sent:?}");
    let heard = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert_heard_the_session_end(&heard);
    assert_eq!(
        dispatched.load(Ordering::SeqCst),
        0,
        "a command was dispatched"
    );
}

/// The routing loop, in its epilogue, reads no command: the read task holds one it cannot hand
/// over when the shutdown starts.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_read_parked_on_the_routing_loop_leaves_the_shutdown_its_budget() {
    let (events_tx, mut unread) = mpsc::channel(1);
    let (mut server, id, mut peer) = server_with_a_peer(events_tx, &mut unread).await;
    for i in 0..3 {
        let command = serde_json::json!({ "command": "getQueue", "i": i });
        peer.send(WsMessage::Text(command.to_string().into()))
            .await
            .unwrap();
    }
    // The first command fills the channel, the next one parks the read task in its send.
    let t0 = std::time::Instant::now();
    while unread.is_empty() && t0.elapsed() < Duration::from_secs(5) {
        tokio::task::yield_now().await;
    }
    assert!(!unread.is_empty(), "no command reached the channel");
    queue_a_session_end(&server, id).await;
    let (_write, read) = peer.split();
    let heard = tokio::spawn(hear_to_the_end(read));
    let started = std::time::Instant::now();
    server.shutdown().await;
    assert!(
        started.elapsed() < SERVER_SHUTDOWN_DEADLINE,
        "the shutdown waited out its deadline on a parked read"
    );
    let heard = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert_heard_the_session_end(&heard);
}

/// A socket's events, from a peer that sends a command and closes while the map is held, the way
/// `send_to_each` holds it: its connect comes first, alone, and the rest follows once the map is let
/// go, in the order the peer sent it, with no entry left behind.
#[cfg(has_connect_server_key)]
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

#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_evicted_client_is_heard_disconnected_once() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    let _peer = connect_peer(port, 4096).await;
    let Some(ClientEvent::Connected(id)) = events.recv().await else {
        panic!("no Connected")
    };
    // The peer never reads: the writer parks on its window and the queue fills behind it.
    let big = serde_json::json!({ "command": "notifyQueueChanged", "pad": "x".repeat(1 << 16) });
    let t0 = std::time::Instant::now();
    while !server.clients.read().await.is_empty() && t0.elapsed() < Duration::from_secs(10) {
        server.send_to_each(&[id], &big).await;
    }
    assert!(server.clients.read().await.is_empty(), "never evicted");
    let end = tokio::time::timeout(Duration::from_secs(5), events.recv()).await;
    assert!(
        matches!(end, Ok(Some(ClientEvent::Disconnected(socket_id))) if socket_id == id),
        "the eviction was never heard"
    );
    let again = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    assert!(again.is_err(), "the socket's end was heard twice");
    server.shutdown().await;
}

#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_never_answers_the_close_holds_the_shutdown_to_its_deadline() {
    use tokio::io::AsyncReadExt;
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, id, peer) = server_with_a_peer(events_tx, &mut events).await;
    drain(events);
    queue_a_session_end(&server, id).await;
    // Below the WebSocket layer: the peer reads, and never writes a Pong or a Close.
    let mut tls = peer.into_inner();
    let heard = tokio::spawn(async move {
        let mut bytes = Vec::new();
        let mut buf = vec![0u8; 1 << 16];
        while let Ok(n) = tls.read(&mut buf).await {
            if n == 0 {
                break;
            }
            bytes.extend_from_slice(&buf[..n]);
        }
        bytes
    });
    let started = std::time::Instant::now();
    server.shutdown().await;
    let took = started.elapsed();
    let bytes = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert!(
        took < SERVER_SHUTDOWN_DEADLINE + Duration::from_millis(500),
        "the shutdown outlived its deadline: {took:?}"
    );
    assert!(
        String::from_utf8_lossy(&bytes).contains("notifySessionEnded"),
        "the session's end never reached the peer"
    );
    assert!(bytes.ends_with(&[0x88, 0x00]), "the Close frame came last");
}

/// The next event of a server, failing the test if none comes.
#[cfg(has_connect_server_key)]
async fn next_event(events: &mut mpsc::Receiver<ClientEvent>) -> ClientEvent {
    tokio::time::timeout(Duration::from_secs(5), events.recv())
        .await
        .expect("no event")
        .expect("the events channel closed")
}

/// A client closed on its own, as TIDAL's receiver closes a phone it told the session is over:
/// what was queued reaches it before the Close, and the routing loop hears the socket gone, once.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_closed_after_its_drain_is_heard_gone_once() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    let peer = connect_peer(port, 1 << 16).await;
    let Some(ClientEvent::Connected(id)) = events.recv().await else {
        panic!("no Connected")
    };
    queue_a_session_end(&server, id).await;
    let (_write, read) = peer.split();
    let heard = tokio::spawn(hear_to_the_end(read));

    server.close_after_drain(id).await;

    let heard = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert_heard_the_session_end(&heard);
    assert!(
        matches!(next_event(&mut events).await, ClientEvent::Disconnected(gone) if gone == id),
        "the close was not reported"
    );
    let again = tokio::time::timeout(Duration::from_millis(500), events.recv()).await;
    assert!(again.is_err(), "more than the close was reported");
    assert!(
        !server.clients.read().await.contains_key(&id),
        "the closed client is listed"
    );
    server.shutdown().await;
}

/// A shutdown that finds a client mid-close waits for its drain: the notices and the Close reach
/// the peer whole, not cut by the shutdown's own cancellation.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_shutdown_during_a_client_close_leaves_its_drain_whole() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, id, peer) = server_with_a_peer(events_tx, &mut events).await;
    drain(events);
    queue_a_session_end(&server, id).await;
    let (_write, read) = peer.split();
    let heard = tokio::spawn(hear_to_the_end(read));

    server.close_after_drain(id).await;
    server.shutdown().await;

    let heard = tokio::time::timeout(Duration::from_secs(5), heard)
        .await
        .expect("the peer never saw its socket end")
        .unwrap();
    assert_heard_the_session_end(&heard);
}

/// A phone that answers nothing is let go at the deadline: reported gone, its tasks ended.
#[cfg(has_connect_server_key)]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_client_that_never_answers_the_close_is_released_at_the_deadline() {
    let (events_tx, mut events) = mpsc::channel(64);
    let (mut server, port, _) = start_on_any_port(events_tx).await;
    let base = alive_tasks();
    let _peer = connect_peer(port, 1 << 16).await;
    let Some(ClientEvent::Connected(id)) = events.recv().await else {
        panic!("no Connected")
    };

    server.close_after_drain(id).await;

    let gone = tokio::time::timeout(Duration::from_secs(6), events.recv()).await;
    assert!(
        matches!(gone, Ok(Some(ClientEvent::Disconnected(gone))) if gone == id),
        "the close was never reported: {:?}",
        gone.is_ok()
    );
    let t0 = std::time::Instant::now();
    while alive_tasks() > base && t0.elapsed() < Duration::from_secs(3) {
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        alive_tasks() <= base,
        "a task of the released client is left"
    );
    server.shutdown().await;
}

/// The server under `policy`, on the port the kernel gave its listener.
#[cfg(has_connect_server_key)]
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
#[cfg(has_connect_server_key)]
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
#[cfg(has_connect_server_key)]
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
#[cfg(has_connect_server_key)]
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
#[cfg(has_connect_server_key)]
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
