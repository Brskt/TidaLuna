//! Clients on a wire the test reads and listeners whose end it can see, for the tests of `server/` and
//! of the receiver. Attached once to `src/connect/ws/server/mod.rs` by `#[path]`.

use super::accept::accept_or_cancel;
use super::{CLIENT_QUEUE, ClientEvent, ClientHandle, WsServer};
use crate::connect::runtime::TaskGroup;
use crate::connect::ws::budget::Share;
use crate::connect::ws::writer;
use std::borrow::Borrow;
use std::collections::HashMap;
use std::sync::Arc;
use tokio::net::TcpListener;
use tokio::sync::{RwLock, mpsc};
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;
use tokio_util::task::{AbortOnDropHandle, TaskTracker};

/// A message built by hand: its share counts against no budget.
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
pub(crate) struct ListenerProbe(std::sync::Weak<()>);

impl ListenerProbe {
    pub(crate) fn closed(&self) -> bool {
        self.0.strong_count() == 0
    }
}

/// A listener on a loopback port the kernel picked, with the marker its probe reads. Fields drop
/// in order: once the probe reads closed, the listener is gone, however its holder ended.
pub(crate) struct ProbedListener {
    listener: TcpListener,
    _alive: Arc<()>,
}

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

impl Borrow<TcpListener> for ProbedListener {
    fn borrow(&self) -> &TcpListener {
        &self.listener
    }
}

/// The listener as `start` runs it, in a task of `tasks` that leaves on `cancel`.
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
