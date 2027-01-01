//! The accept loop: a seat and a task of its own for each connection.

use std::borrow::Borrow;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use tokio::net::TcpListener;
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;

use super::socket::serve_socket;
use super::{Seat, Shared};
use crate::connect::ws::intake::AcceptBackoff;

/// Await the next inbound connection, returning `None` if `cancel` fires
/// first: the accept loop breaks instead of blocking inside `accept()`.
pub(super) async fn accept_or_cancel(
    listener: &TcpListener,
    cancel: &CancellationToken,
) -> Option<std::io::Result<(tokio::net::TcpStream, std::net::SocketAddr)>> {
    tokio::select! {
        biased;
        _ = cancel.cancelled() => None,
        res = listener.accept() => Some(res),
    }
}

pub(super) async fn accept_loop<L: Borrow<TcpListener>>(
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

#[cfg(test)]
#[path = "../../../../tests/unit/connect/ws/server/accept.rs"]
mod tests;
