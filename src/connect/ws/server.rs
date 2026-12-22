use futures_util::StreamExt;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{RwLock, mpsc};
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crate::connect::runtime::TaskGroup;
use crate::connect::ws::budget::{InboundBudget, Share};
use crate::connect::ws::close::{CLOSE_DEADLINE, ReadEnd, answer_close, read_to_end};
use crate::connect::ws::intake::{AcceptBackoff, Arrival, Roster};
use crate::connect::ws::tls::build_tls_acceptor;
use crate::connect::ws::writer;

/// A client socket's life as the routing loop hears it, every socket on one channel. `Connected`
/// is queued before the socket's read loop exists and `Disconnected` is that loop's last send, so
/// a socket's events are taken in the order they happened: connect, messages, disconnect.
pub(crate) enum ClientEvent {
    Connected(u32),
    Message {
        socket_id: u32,
        message: serde_json::Value,
        /// The message's share of the inbound budget, its text's length, given back when the
        /// event is dropped: what is read and not yet handled stays within the budget.
        held: Share,
    },
    Disconnected(u32),
}

/// Per-client task state (kept out of `TaskGroup`, which needs static names).
///
/// Dropping the entry ends the client: its token is cancelled, which the read loop leaves on
/// to report the disconnect, and the heartbeat and the writer are aborted. `shutdown` first
/// cancels `closing` for every registered client, whose read loop observes it even parked in
/// a send.
struct ClientHandle {
    peer: IpAddr,
    write_tx: mpsc::Sender<WsMessage>,
    cancel: DropGuard,
    /// Cancelled by `shutdown` and `close_after_drain`: the read loop stops serving, then reads to
    /// the end of the stream.
    closing: CancellationToken,
    /// Cancelled with `closing` by `close_after_drain` alone: the read loop then reports the
    /// disconnect once it has read to the end, which a `shutdown` has no loop left to take.
    leaving: CancellationToken,
    read_task: tokio::task::JoinHandle<()>,
    heartbeat_task: AbortOnDropHandle<()>,
    /// Awaited, up to a deadline, for what was queued to be written: by `shutdown` and by each
    /// closer.
    write_task: AbortOnDropHandle<()>,
}

/// WebSocket server for the receiver (accepts connections from mobile TIDAL clients).
pub(crate) struct WsServer {
    tasks: Arc<TaskGroup>,
    clients: Arc<RwLock<HashMap<u32, ClientHandle>>>,
    /// The drains of the clients `close_after_drain` is closing, which `shutdown` waits for.
    closers: TaskTracker,
}

const SERVER_SHUTDOWN_DEADLINE: Duration = CLOSE_DEADLINE;

/// Messages a client may leave untaken before it counts as no longer reading.
const CLIENT_QUEUE: usize = 64;

/// Cap on a single inbound WS message. The largest a phone sends is a `loadCloudQueue` of a few
/// KB, the queue's items coming by HTTP, never on this socket. Parsed, a message holds up to 105
/// times its text: the cap keeps one tree under 7 MB.
const MAX_WS_MESSAGE_BYTES: usize = 64 * 1024;

/// Inbound text read and not yet handled by the routing loop, all sockets together. A reader
/// waits for its message's share before parsing it; the trees queued for the loop stay bounded.
const INBOUND_BUDGET_BYTES: usize = 256 * 1024;

/// Sockets held at once, from their accept to their end, in a session or not.
const MAX_SOCKETS: NonZeroUsize = NonZeroUsize::new(32).unwrap();

/// Longest a peer may take over the TLS and WebSocket handshakes together.
const HANDSHAKE_DEADLINE: Duration = Duration::from_secs(10);

/// The bounds the server holds its sockets to: `serve` runs the constants above, a test shrinks
/// them.
#[derive(Clone, Copy)]
struct Policy {
    handshake_deadline: Duration,
    sockets: NonZeroUsize,
    frame_cap: usize,
    inbound_budget: usize,
}

impl Default for Policy {
    fn default() -> Self {
        Self {
            handshake_deadline: HANDSHAKE_DEADLINE,
            sockets: MAX_SOCKETS,
            frame_cap: MAX_WS_MESSAGE_BYTES,
            inbound_budget: INBOUND_BUDGET_BYTES,
        }
    }
}

/// Every socket's seat and the token that ends it, from its accept on.
struct Seats {
    roster: Roster,
    kills: HashMap<u32, CancellationToken>,
}

/// A socket's seat, given up when the socket ends, however it ends.
struct Seat {
    id: u32,
    seats: Arc<Mutex<Seats>>,
}

impl Seat {
    /// Seats socket `id`, ending the socket it displaces. The eviction and the new seat are one
    /// step under the lock: the count never runs past the roster's bound.
    fn take(seats: &Arc<Mutex<Seats>>, id: u32, addr: SocketAddr, kill: CancellationToken) -> Self {
        let mut held = seats.lock().unwrap_or_else(|e| e.into_inner());
        if let Arrival::Evict(victim) = held.roster.arrive(id, addr.ip()) {
            if let Some(victim_kill) = held.kills.remove(&victim) {
                victim_kill.cancel();
            }
            crate::vprintln!(
                "[connect::ws::server] Server full: client {} gives its seat to {}",
                victim,
                addr
            );
        }
        held.kills.insert(id, kill);
        Self {
            id,
            seats: seats.clone(),
        }
    }
}

impl Drop for Seat {
    fn drop(&mut self) {
        let mut held = self.seats.lock().unwrap_or_else(|e| e.into_inner());
        held.roster.leave(self.id);
        held.kills.remove(&self.id);
    }
}

/// What the accept loop hands each connection task.
#[derive(Clone)]
struct Shared {
    tls_acceptor: TlsAcceptor,
    clients: Arc<RwLock<HashMap<u32, ClientHandle>>>,
    events_tx: mpsc::Sender<ClientEvent>,
    seats: Arc<Mutex<Seats>>,
    budget: InboundBudget,
    policy: Policy,
}

impl WsServer {
    /// Start listening on the given port.
    pub async fn start(port: u16, events_tx: mpsc::Sender<ClientEvent>) -> anyhow::Result<Self> {
        let listener = TcpListener::bind(("0.0.0.0", port)).await?;
        let server = Self::serve(listener, events_tx)?;
        crate::vprintln!("[connect::ws::server] Listening on port {}", port);
        Ok(server)
    }

    /// Serves on a listener already bound. Split from `start` so a test can bind port 0 and read
    /// the port it got, where probing for a free one races every other bind. Generic over how the
    /// listener is held so that test can also hand over one whose drop it observes.
    fn serve<L>(listener: L, events_tx: mpsc::Sender<ClientEvent>) -> anyhow::Result<Self>
    where
        L: Borrow<TcpListener> + Send + Sync + 'static,
    {
        Self::serve_with(listener, events_tx, Policy::default())
    }

    /// `serve`, its sockets held to `policy`.
    fn serve_with<L>(
        listener: L,
        events_tx: mpsc::Sender<ClientEvent>,
        policy: Policy,
    ) -> anyhow::Result<Self>
    where
        L: Borrow<TcpListener> + Send + Sync + 'static,
    {
        let budget = InboundBudget::new(policy.inbound_budget, policy.frame_cap)?;
        let tls_acceptor = build_tls_acceptor()?;
        let clients: Arc<RwLock<HashMap<u32, ClientHandle>>> =
            Arc::new(RwLock::new(HashMap::new()));
        let next_socket_id = Arc::new(AtomicU32::new(1));
        let shared = Shared {
            tls_acceptor,
            clients: clients.clone(),
            events_tx,
            seats: Arc::new(Mutex::new(Seats {
                roster: Roster::new(policy.sockets),
                kills: HashMap::new(),
            })),
            budget,
            policy,
        };

        let tasks = Arc::new(TaskGroup::new());
        let cancel = tasks.cancel_token();
        tasks.spawn(
            "ws-server-listener",
            accept_loop(listener, shared, next_socket_id, cancel),
        )?;

        Ok(Self {
            tasks,
            clients,
            closers: TaskTracker::new(),
        })
    }

    /// Send a message to a specific client (unicast).
    ///
    /// Never waits on the peer. A client whose queue is full has left `CLIENT_QUEUE` messages
    /// untaken: it stopped reading, and it is dropped along with the message.
    pub async fn send_to(&self, socket_id: u32, message: &serde_json::Value) -> anyhow::Result<()> {
        let text = serde_json::to_string(message)?;
        let queued = {
            let clients = self.clients.read().await;
            let Some(client) = clients.get(&socket_id) else {
                return Err(anyhow::anyhow!("No client with socket_id {}", socket_id));
            };
            client.write_tx.try_send(WsMessage::Text(text.into()))
        };
        if let Err(e) = queued {
            self.evict(&[socket_id]).await;
            return Err(anyhow::anyhow!("Client {} dropped: {}", socket_id, e));
        }
        Ok(())
    }

    /// Send a message to each of `socket_ids` still connected (multicast), dropping those that
    /// stopped reading. No call reaches a client it does not name: the server has no send to all.
    pub async fn send_to_each(&self, socket_ids: &[u32], message: &serde_json::Value) {
        let text = match serde_json::to_string(message) {
            Ok(t) => t,
            Err(_) => return,
        };
        let msg = WsMessage::Text(text.into());
        let stalled: Vec<u32> = {
            let clients = self.clients.read().await;
            socket_ids
                .iter()
                .filter(|socket_id| {
                    clients
                        .get(socket_id)
                        .is_some_and(|client| client.write_tx.try_send(msg.clone()).is_err())
                })
                .copied()
                .collect()
        };
        if !stalled.is_empty() {
            self.evict(&stalled).await;
        }
    }

    /// The address `socket_id` connected from, while it is connected.
    pub async fn peer_of(&self, socket_id: u32) -> Option<IpAddr> {
        let clients = self.clients.read().await;
        clients.get(&socket_id).map(|client| client.peer)
    }

    /// Closes the client `socket_id` once what is queued for it is written, as `shutdown` does for
    /// all of them: a notice sent just before reaches the peer ahead of the Close. The client leaves
    /// the map at once; its read loop reports the disconnect at the end of its stream, or at the
    /// deadline.
    pub async fn close_after_drain(&self, socket_id: u32) {
        let Some(client) = self.clients.write().await.remove(&socket_id) else {
            return;
        };
        let ClientHandle {
            peer: _,
            write_tx,
            cancel,
            closing,
            leaving,
            read_task,
            heartbeat_task,
            write_task,
        } = client;
        // As in `shutdown`, the read loop stops serving: a command that follows the notice is
        // read and dropped. The disconnect is reported once it has read to the end.
        leaving.cancel();
        closing.cancel();
        // The heartbeat, dropped here, holds the only other sender. With it and the handle's own
        // gone, the writer runs to the end of its queue and closes.
        drop(write_tx);
        drop(heartbeat_task);
        self.closers.spawn(async move {
            let (mut write_task, mut read_task) = (write_task, read_task);
            let _ = tokio::time::timeout(CLOSE_DEADLINE, async {
                let _ = (&mut write_task).await;
                let _ = (&mut read_task).await;
            })
            .await;
            // Past the deadline the guard's token, which the read loop leaves on to report the
            // disconnect, ends a peer that never answered; the writer's handle aborts a parked send.
            drop(cancel);
        });
    }

    /// Disconnect clients that no longer take their queue: dropping the entry ends them, and their
    /// read loop, left on the cancelled token, reports the disconnect.
    async fn evict(&self, socket_ids: &[u32]) {
        let mut clients = self.clients.write().await;
        for socket_id in socket_ids {
            if clients.remove(socket_id).is_some() {
                crate::vprintln!(
                    "[connect::ws::server] Client {} stopped reading: disconnecting",
                    socket_id
                );
            }
        }
    }

    /// Shut down the server and all client connections.
    ///
    /// What was queued before the call is written before the close frame: the writers drain first.
    /// Cancelled, their biased select would drop every message not yet taken, the session's end
    /// among them. A socket is released once its stream is read to the end: released on bytes
    /// still unread, it would be reset, and the reset discards what the peer has yet to receive.
    pub async fn shutdown(&mut self) {
        // Each writer keeps its token uncancelled until it is done: cancelled, it would stop
        // taking its queue.
        let mut ending: Vec<(DropGuard, AbortOnDropHandle<()>, AbortOnDropHandle<()>)> = {
            let mut clients = self.clients.write().await;
            clients
                .drain()
                .map(|(_, client)| {
                    // The heartbeat, dropped here, holds the only other sender. With it and the
                    // handle's own gone, the writer runs to the end of its queue and closes.
                    client.closing.cancel();
                    (
                        client.cancel,
                        client.write_task,
                        AbortOnDropHandle::new(client.read_task),
                    )
                })
                .collect()
        };
        // The drains of clients being closed are waited for in the same budget, before anything
        // is cancelled: the token below would cut them.
        self.closers.close();
        let _ = tokio::time::timeout(SERVER_SHUTDOWN_DEADLINE, async {
            tokio::join!(self.closers.wait(), async {
                for (_, writer, reader) in ending.iter_mut() {
                    let _ = writer.await;
                    let _ = reader.await;
                }
            });
        })
        .await;
        // A peer that stopped reading leaves its writer parked in a send, and one that never
        // answers the Close leaves its reader waiting: the drop aborts both.
        drop(ending);

        // Cancelling the TaskGroup token stops the accept loop's select! and,
        // as the parent of every per-client token, the loops of any client
        // accepted during the flush; the drain below reclaims those.
        let report = self.tasks.shutdown(SERVER_SHUTDOWN_DEADLINE).await;
        if !report.panicked.is_empty() {
            crate::vprintln!(
                "[connect::ws::server] Listener panicked: {:?}",
                report.panicked
            );
        }

        let mut clients = self.clients.write().await;
        for (_, client) in clients.drain() {
            client.read_task.abort();
        }

        crate::vprintln!("[connect::ws::server] Shut down");
    }
}

/// Await the next inbound connection, returning `None` if `cancel` fires
/// first: the accept loop breaks instead of blocking inside `accept()`.
async fn accept_or_cancel(
    listener: &TcpListener,
    cancel: &CancellationToken,
) -> Option<std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = listener.accept() => Some(res),
    }
}

async fn accept_loop<L: Borrow<TcpListener>>(
    listener: L,
    shared: Shared,
    next_socket_id: Arc<AtomicU32>,
    cancel: CancellationToken,
) {
    // Each socket is served by a task of its own, aborted with the set when the loop ends: no
    // peer holds the accept, and no handshake outlives the server.
    let mut connections = JoinSet::new();
    let mut backoff = AcceptBackoff::default();
    loop {
        while let Some(ended) = connections.try_join_next() {
            if let Err(e) = ended
                && e.is_panic()
            {
                crate::verr!("[connect::ws::server] A connection task panicked: {}", e);
            }
        }
        let (stream, addr) = match accept_or_cancel(listener.borrow(), &cancel).await {
            None => break,
            Some(Ok(s)) => {
                backoff.accepted();
                s
            }
            Some(Err(e)) => {
                crate::vprintln!("[connect::ws::server] Accept error: {}", e);
                let pause = backoff.failed();
                if cancel
                    .run_until_cancelled(tokio::time::sleep(pause))
                    .await
                    .is_none()
                {
                    break;
                }
                continue;
            }
        };
        // Without it, a phone that never reaches this socket and one stuck in the handshakes
        // below leave the same silence.
        crate::vprintln!("[connect::ws::server] TCP connection from {}", addr);

        // Numbered at the accept, ids follow arrival order, which the roster reads as age.
        let socket_id = next_socket_id.fetch_add(1, Ordering::Relaxed);
        // Per-client cancellation from the accept on: a child of the server token (shutdown
        // cancels it), also cancelled on its own when the socket loses its seat or disconnects,
        // mid-handshake included.
        let client_cancel = cancel.child_token();
        let seat = Seat::take(&shared.seats, socket_id, addr, client_cancel.clone());
        connections.spawn(serve_socket(
            socket_id,
            stream,
            addr,
            seat,
            client_cancel,
            shared.clone(),
        ));
    }
}

/// One socket from its accept: the handshakes under their deadline, then the tasks that serve it.
async fn serve_socket(
    socket_id: u32,
    stream: TcpStream,
    addr: SocketAddr,
    seat: Seat,
    client_cancel: CancellationToken,
    shared: Shared,
) {
    let Shared {
        tls_acceptor,
        clients,
        events_tx,
        budget,
        policy,
        ..
    } = shared;

    let handshakes = async {
        let tls_stream = match tls_acceptor.accept(stream).await {
            Ok(s) => s,
            Err(e) => {
                crate::vprintln!(
                    "[connect::ws::server] TLS handshake failed from {}: {}",
                    addr,
                    e
                );
                return None;
            }
        };
        crate::vprintln2!("[connect::ws::server] TLS handshake done with {}", addr);

        let ws_config = super::capped(policy.frame_cap);
        match tokio_tungstenite::accept_async_with_config(tls_stream, Some(ws_config)).await {
            Ok(s) => Some(s),
            Err(e) => {
                crate::vprintln!(
                    "[connect::ws::server] WS handshake failed from {}: {}",
                    addr,
                    e
                );
                None
            }
        }
    };
    // The token ends a socket that lost its seat or a server shutting down, the deadline a peer
    // that never finishes: either way, only this task waited.
    let ws_stream = tokio::select! {
        biased;
        _ = client_cancel.cancelled() => return,
        done = tokio::time::timeout(policy.handshake_deadline, handshakes) => match done {
            Ok(Some(s)) => s,
            Ok(None) => return,
            Err(_) => {
                crate::vprintln!(
                    "[connect::ws::server] Handshakes with {} past their deadline: dropped",
                    addr
                );
                return;
            }
        },
    };

    crate::vprintln!(
        "[connect::ws::server] Client {} connected from {}",
        socket_id,
        addr
    );

    // Queued before the read loop exists, it reaches the routing loop ahead of everything
    // that loop sends for this socket. The token is raced: the routing loop, in its epilogue,
    // takes nothing more, and a full channel would hold this task past the shutdown deadline.
    let connected = tokio::select! {
        biased;
        _ = client_cancel.cancelled() => return,
        sent = events_tx.send(ClientEvent::Connected(socket_id)) => sent,
    };
    if connected.is_err() {
        crate::vprintln!(
            "[connect::ws::server] Dropped client {} (routing loop gone)",
            socket_id
        );
        return;
    }

    let (write, read) = ws_stream.split();

    let closing = CancellationToken::new();
    let leaving = CancellationToken::new();

    // Write task: forward mpsc -> WS sink, exit on cancel or when the queue closes.
    let (write_tx, write_rx) = mpsc::channel::<WsMessage>(CLIENT_QUEUE);
    let write_task = AbortOnDropHandle::new(tokio::spawn(writer::run(
        write,
        write_rx,
        client_cancel.clone(),
    )));

    // Pong tracker
    let pong_received = Arc::new(AtomicBool::new(true));
    let client_alive = Arc::new(AtomicBool::new(true));

    // Held from before the read task exists until its entry is in. The read loop's cleanup
    // takes the same lock and always finds the entry it removes: a peer gone at once leaves
    // no entry behind, its writer and socket held by nobody's read loop.
    let mut registry = clients.write().await;

    // Read task: WS stream -> dispatch, exit on cancel or once `closing` has it read to the end.
    let read_task = {
        let clients = clients.clone();
        let events_tx = events_tx.clone();
        let pong_received = pong_received.clone();
        let client_alive = client_alive.clone();
        let cancel = client_cancel.clone();
        let closing = closing.clone();
        let leaving = leaving.clone();
        let budget = budget.clone();
        tokio::spawn(async move {
            read_until_gone(
                socket_id,
                read,
                &events_tx,
                &budget,
                &pong_received,
                &cancel,
                &closing,
            )
            .await;
            // Its seat goes with the stream, not once the routing loop takes the report.
            drop(seat);
            report_disconnect(
                socket_id,
                &events_tx,
                &clients,
                &client_alive,
                &closing,
                &leaving,
            )
            .await;
        })
    };

    // Per-client heartbeat
    let heartbeat_task = {
        let write_tx = write_tx.clone();
        let pong_received = pong_received.clone();
        let client_alive = client_alive.clone();
        let timeout_cancel = client_cancel.clone();
        AbortOnDropHandle::new(tokio::spawn(async move {
            super::heartbeat::run(write_tx, pong_received, client_alive, move || async move {
                crate::vprintln!(
                    "[connect::ws::server] Client {} ping timeout, disconnecting",
                    socket_id
                );
                // The read loop leaves on the token and removes the entry, whose drop
                // ends the writer and this heartbeat.
                timeout_cancel.cancel();
            })
            .await;
        }))
    };

    registry.insert(
        socket_id,
        ClientHandle {
            peer: addr.ip(),
            write_tx,
            cancel: client_cancel.drop_guard(),
            closing,
            leaving,
            read_task,
            heartbeat_task,
            write_task,
        },
    );
    drop(registry);
}

type WsRead = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_rustls::server::TlsStream<tokio::net::TcpStream>>,
>;

/// Serves the socket's reads until it ends, then lets its read half go. The writer holds the
/// other half until the report drops the entry: the socket is closed then, before the report
/// waits on a routing loop that may be busy for minutes.
async fn read_until_gone(
    socket_id: u32,
    mut read: WsRead,
    events_tx: &mpsc::Sender<ClientEvent>,
    budget: &InboundBudget,
    pong_received: &AtomicBool,
    cancel: &CancellationToken,
    closing: &CancellationToken,
) {
    // `closing` preempts every await of the loop: the socket is being closed by the server.
    let served = tokio::select! {
        biased;
        _ = closing.cancelled() => false,
        () = async {
            let end =
                client_read_loop(socket_id, &mut read, events_tx, budget, pong_received, cancel)
                    .await;
            // A server's reply ends its stream at once.
            tokio::select! {
                biased;
                _ = cancel.cancelled() => {}
                _ = answer_close(end, &mut read) => {}
            }
        } => true,
    };
    if !served {
        // Our close, bounded by the token: the closer cancels it at its deadline.
        tokio::select! {
            biased;
            _ = cancel.cancelled() => {}
            _ = read_to_end(&mut read) => {}
        }
    }
}

/// Whether a socket that is done is reported to the routing loop.
#[derive(Debug, PartialEq, Eq)]
enum Departure {
    Report,
    /// A `shutdown` took the socket: its routing loop, in its epilogue, takes no event.
    Silent,
}

impl Departure {
    /// A `shutdown` cancels `closing` alone; `close_after_drain` cancels `leaving` first, and its
    /// client is still reported, or the loop would hold the socket for good.
    fn of(closing: &CancellationToken, leaving: &CancellationToken) -> Self {
        if closing.is_cancelled() && !leaving.is_cancelled() {
            Self::Silent
        } else {
            Self::Report
        }
    }
}

async fn client_read_loop(
    socket_id: u32,
    read: &mut WsRead,
    events_tx: &mpsc::Sender<ClientEvent>,
    budget: &InboundBudget,
    pong_received: &AtomicBool,
    cancel: &CancellationToken,
) -> ReadEnd {
    loop {
        let result = tokio::select! {
            biased;
            _ = cancel.cancelled() => return ReadEnd::Stopped,
            r = read.next() => match r {
                Some(r) => r,
                None => {
                    crate::vprintln!("[connect::ws::server] Client {socket_id}: stream ended");
                    return ReadEnd::Stopped;
                }
            },
        };
        match result {
            Ok(WsMessage::Text(text)) => {
                // Waits are raced with the token: a socket that lost its seat, parked behind a
                // busy routing loop, still ends. The frame cap keeps a message within the budget.
                let held = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return ReadEnd::Stopped,
                    held = budget.take(text.len()) => match held {
                        Some(held) => held,
                        None => return ReadEnd::Stopped,
                    },
                };
                if let Ok(json) = serde_json::from_str::<serde_json::Value>(&text) {
                    let message = ClientEvent::Message {
                        socket_id,
                        message: json,
                        held,
                    };
                    let dispatched = tokio::select! {
                        biased;
                        _ = cancel.cancelled() => return ReadEnd::Stopped,
                        sent = events_tx.send(message) => sent,
                    };
                    if dispatched.is_err() {
                        crate::vprintln!(
                            "[connect::ws::server] Dropped inbound message from {} (routing loop gone)",
                            socket_id
                        );
                    }
                } else {
                    crate::vprintln!(
                        "[connect::ws::server] Client {socket_id}: {} bytes that are not JSON, dropped",
                        text.len()
                    );
                }
            }
            Ok(WsMessage::Pong(_)) => {
                pong_received.store(true, Ordering::Relaxed);
            }
            Ok(WsMessage::Close(frame)) => {
                match frame {
                    Some(frame) => crate::vprintln!(
                        "[connect::ws::server] Client {socket_id} closed: code {}, reason {:?}",
                        u16::from(frame.code),
                        crate::util::truncate_str(&frame.reason, 200)
                    ),
                    None => {
                        crate::vprintln!("[connect::ws::server] Client {socket_id} closed: no code")
                    }
                }
                return ReadEnd::PeerClosed;
            }
            // An app that crashes leaves this way, without a Close.
            Err(e) => {
                crate::vprintln!(
                    "[connect::ws::server] Client {socket_id} cut without a Close: {e}"
                );
                return ReadEnd::Stopped;
            }
            _ => {}
        }
    }
}

/// Client disconnected: removes its entry, and tells the routing loop unless `shutdown` took it.
async fn report_disconnect(
    socket_id: u32,
    events_tx: &mpsc::Sender<ClientEvent>,
    clients: &RwLock<HashMap<u32, ClientHandle>>,
    client_alive: &AtomicBool,
    closing: &CancellationToken,
    leaving: &CancellationToken,
) {
    client_alive.store(false, Ordering::Relaxed);
    let mut clients_guard = clients.write().await;
    // Dropping the removed entry ends the heartbeat and the writer.
    clients_guard.remove(&socket_id);
    // Read under the lock, which `shutdown` holds to cancel `closing`: once the entry is out,
    // nothing cancels it any more, and the send below cannot be told to stop.
    let departure = Departure::of(closing, leaving);
    drop(clients_guard);
    if departure == Departure::Silent {
        return;
    }

    crate::vprintln!("[connect::ws::server] Client {} disconnected", socket_id);
    // Every end of the socket but `shutdown`'s passes here: the peer's, and the server's
    // (heartbeat verdict, eviction, a close of its own) through its token.
    if events_tx
        .send(ClientEvent::Disconnected(socket_id))
        .await
        .is_err()
    {
        crate::vprintln!(
            "[connect::ws::server] Dropped Disconnected({}) event",
            socket_id
        );
    }
}

/// A message built by hand: its share counts against no budget.
#[cfg(test)]
impl ClientEvent {
    pub(crate) fn message(socket_id: u32, message: serde_json::Value) -> Self {
        Self::Message {
            socket_id,
            message,
            held: Share::none(),
        }
    }
}

/// The server as `start` builds it, the TLS accept aside, with one client (`socket_id`) whose
/// socket is the returned wire. The returned sender lets a test fill the queue; kept, the
/// writer never sees its queue close. The read task stands in for a peer that answers the Close
/// at once: it ends on `closing`.
#[cfg(test)]
impl WsServer {
    pub(crate) async fn with_client_for_test(
        socket_id: u32,
        wire_capacity: usize,
    ) -> (
        Self,
        ListenerProbe,
        mpsc::Receiver<WsMessage>,
        mpsc::Sender<WsMessage>,
    ) {
        let tasks = Arc::new(TaskGroup::new());
        let cancel = tasks.cancel_token();
        let listener = spawn_test_listener(&tasks, cancel.clone()).await;
        let (client, wire_rx, filler) = test_client(&cancel, wire_capacity);
        let clients = Arc::new(RwLock::new(HashMap::from([(socket_id, client)])));
        let closers = TaskTracker::new();
        (
            Self {
                tasks,
                clients,
                closers,
            },
            listener,
            wire_rx,
            filler,
        )
    }

    /// Another client (`socket_id`) on the server, its socket the returned wire.
    pub(crate) async fn add_client_for_test(
        &self,
        socket_id: u32,
        wire_capacity: usize,
    ) -> mpsc::Receiver<WsMessage> {
        let (client, wire_rx, filler) = test_client(&self.tasks.cancel_token(), wire_capacity);
        // The handle and the heartbeat stand-in hold senders already: the writer keeps its queue
        // open without this one.
        drop(filler);
        self.clients.write().await.insert(socket_id, client);
        wire_rx
    }
}

/// One client as `start` builds it, its socket the returned wire and the sender the filler.
#[cfg(test)]
fn test_client(
    cancel: &CancellationToken,
    wire_capacity: usize,
) -> (
    ClientHandle,
    mpsc::Receiver<WsMessage>,
    mpsc::Sender<WsMessage>,
) {
    let client_cancel = cancel.child_token();
    let (wire_tx, wire_rx) = mpsc::channel::<WsMessage>(wire_capacity);
    let (write_tx, write_rx) = mpsc::channel::<WsMessage>(CLIENT_QUEUE);
    let write_task = tokio::spawn(writer::run(
        tokio_util::sync::PollSender::new(wire_tx),
        write_rx,
        client_cancel.clone(),
    ));
    let heartbeat_tx = write_tx.clone();
    let filler = write_tx.clone();
    let heartbeat_task = tokio::spawn(async move {
        let _held = heartbeat_tx;
        std::future::pending::<()>().await;
    });
    let closing = CancellationToken::new();
    let client = ClientHandle {
        peer: std::net::Ipv4Addr::LOCALHOST.into(),
        write_tx,
        cancel: client_cancel.drop_guard(),
        closing: closing.clone(),
        leaving: CancellationToken::new(),
        read_task: tokio::spawn(async move { closing.cancelled().await }),
        heartbeat_task: AbortOnDropHandle::new(heartbeat_task),
        write_task: AbortOnDropHandle::new(write_task),
    };
    (client, wire_rx, filler)
}

/// Reads whether a test listener is closed. Rebinding its port instead races every socket the
/// kernel hands that ephemeral port to once it is free, another test's listener among them.
#[cfg(test)]
pub(crate) struct ListenerProbe(std::sync::Weak<()>);

#[cfg(test)]
impl ListenerProbe {
    pub(crate) fn closed(&self) -> bool {
        self.0.strong_count() == 0
    }
}

/// A listener on a loopback port the kernel picked, with the marker its probe reads. Fields drop
/// in order: once the probe reads closed, the listener is gone, however its holder ended.
#[cfg(test)]
pub(crate) struct ProbedListener {
    listener: TcpListener,
    _alive: Arc<()>,
}

#[cfg(test)]
impl ProbedListener {
    pub(crate) async fn bind() -> (Self, ListenerProbe) {
        let alive = Arc::new(());
        let probe = ListenerProbe(Arc::downgrade(&alive));
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        (
            Self {
                listener,
                _alive: alive,
            },
            probe,
        )
    }

    #[cfg(has_connect_server_key)]
    pub(crate) fn port(&self) -> u16 {
        self.listener.local_addr().unwrap().port()
    }
}

#[cfg(test)]
impl Borrow<TcpListener> for ProbedListener {
    fn borrow(&self) -> &TcpListener {
        &self.listener
    }
}

/// The listener as `start` runs it, in a task of `tasks` that leaves on `cancel`.
#[cfg(test)]
pub(crate) async fn spawn_test_listener(
    tasks: &TaskGroup,
    cancel: CancellationToken,
) -> ListenerProbe {
    let (held, probe) = ProbedListener::bind().await;
    tasks
        .spawn("ws-server-listener", async move {
            while accept_or_cancel(held.borrow(), &cancel).await.is_some() {}
        })
        .unwrap();
    probe
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/ws/server.rs"]
mod tests;
