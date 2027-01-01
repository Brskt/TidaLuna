use std::borrow::Borrow;
use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::num::NonZeroUsize;
use std::sync::atomic::AtomicU32;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc};
use tokio_rustls::TlsAcceptor;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

use crate::connect::runtime::TaskGroup;
use crate::connect::ws::budget::{InboundBudget, Share};
use crate::connect::ws::close::CLOSE_DEADLINE;
use crate::connect::ws::intake::{Arrival, Roster};
use crate::connect::ws::tls::build_tls_acceptor;

mod accept;
mod socket;

use accept::accept_loop;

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

#[cfg(test)]
#[path = "../../../../tests/unit/connect/ws/server.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/connect/ws/server/fixture.rs"]
mod fixture;

#[cfg(all(test, has_connect_server_key))]
#[path = "../../../../tests/unit/connect/ws/server/peer.rs"]
mod peer;
