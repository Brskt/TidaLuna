//! One client's socket, from its handshakes to the report of its disconnect.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use futures_util::StreamExt;
use tokio::net::TcpStream;
use tokio::sync::{RwLock, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use super::{CLIENT_QUEUE, ClientEvent, ClientHandle, Seat, Shared};
use crate::connect::ws::budget::InboundBudget;
use crate::connect::ws::close::{ReadEnd, answer_close, read_to_end};
use crate::connect::ws::{capped, heartbeat, writer};

/// One socket from its accept: the handshakes under their deadline, then the tasks that serve it.
pub(super) async fn serve_socket(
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

        let ws_config = capped(policy.frame_cap);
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
            heartbeat::run(write_tx, pong_received, client_alive, move || async move {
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

#[cfg(all(test, has_connect_server_key))]
#[path = "../../../../tests/unit/connect/ws/server/socket.rs"]
mod tests;
