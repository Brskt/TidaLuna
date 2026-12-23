use futures_util::StreamExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use tokio_util::sync::CancellationToken;
use tokio_util::task::AbortOnDropHandle;

use crate::connect::consts;
use crate::connect::ws::budget::{InboundBudget, Share};
use crate::connect::ws::close::{CLOSE_DEADLINE, ReadEnd, answer_close, read_to_end};
use crate::connect::ws::pending::{PendingRequests, Registered, Resolution};
use crate::connect::ws::send_error::{Full, SendError};

type WsRead = futures_util::stream::SplitStream<
    tokio_tungstenite::WebSocketStream<tokio_tungstenite::MaybeTlsStream<tokio::net::TcpStream>>,
>;

pub(crate) enum WsClientEvent {
    /// A device frame, with the length of the text it was parsed from.
    Message {
        frame: serde_json::Value,
        bytes: usize,
        /// The frame's share of the connection's inbound budget, given back once the frame is
        /// handled or set aside: frames read ahead of their consumer stay within the budget.
        held: Share,
    },
    ConnectionLost,
    Error(String),
}

#[cfg(test)]
impl WsClientEvent {
    /// The event a device sending `frame` produces.
    pub(crate) fn message(frame: serde_json::Value) -> Self {
        let bytes = frame.to_string().len();
        Self::Message {
            frame,
            bytes,
            held: Share::none(),
        }
    }
}

#[cfg(test)]
impl WsClient {
    /// A connected client whose writer never runs: its queue fills until the test reads it. Needs a
    /// runtime, for the heartbeat handle it holds.
    pub(crate) fn stalled() -> (Self, mpsc::Receiver<WsMessage>) {
        let (write_tx, write_rx) = mpsc::channel(WRITE_QUEUE_CAPACITY);
        let client = Self {
            write_tx,
            pending: Arc::new(PendingRequests::new()),
            connected: Arc::new(AtomicBool::new(true)),
            cancel: CancellationToken::new(),
            closing: CancellationToken::new(),
            _heartbeat_task: AbortOnDropHandle::new(tokio::spawn(async {})),
        };
        (client, write_rx)
    }
}

/// Cap on a frame from a device. A device only notifies (one track's metadata, a server error's
/// body), and parsed, a frame weighs up to 105 times its text.
const MAX_DEVICE_FRAME_BYTES: usize = 256 * 1024;

/// Device text read and not yet handled, per connection: one frame at the cap, or 32 of
/// the largest a device sends (a track's metadata, under 8 KiB).
const DEVICE_INBOUND_BUDGET_BYTES: usize = MAX_DEVICE_FRAME_BYTES;

/// Bound on a dial (TCP, TLS, WS upgrade): without it an address nothing answers on holds the
/// caller for the OS connect timeout. Half of what a command then gets (`CMD_TIMEOUT`).
const DIAL_TIMEOUT: Duration = Duration::from_secs(5);

const WRITE_QUEUE_CAPACITY: usize = 64;

/// Places on the write queue that commands never take, kept free for the Pings queued before the
/// heartbeat's verdict and for one end session per `stopCasting` value.
const RESERVED_FRAMES: usize = consts::MAX_UNANSWERED_PINGS as usize + 2;

const _: () = assert!(RESERVED_FRAMES < WRITE_QUEUE_CAPACITY);

/// The answer to a command already on the write queue.
pub(crate) struct PendingReply {
    rx: tokio::sync::oneshot::Receiver<serde_json::Value>,
    /// Gives the request's place back however the reply ends: answered, timed out, or dropped.
    _place: Registered,
}

impl PendingReply {
    pub(crate) async fn wait(self, timeout_dur: Duration) -> Result<serde_json::Value, SendError> {
        match tokio::time::timeout(timeout_dur, self.rx).await {
            Ok(Ok(response)) => Ok(response),
            Ok(Err(_)) => Err(SendError::Cancelled),
            Err(_) => Err(SendError::TimedOut),
        }
    }
}

/// Connection-scoped WebSocket TLS client (controller -> device).
/// Each instance owns its connection - reconnect = new WsClient.
///
/// Dropping the last holder closes it after what is queued is written (see `Drop`);
/// `shutdown()` is the immediate stop.
pub(crate) struct WsClient {
    write_tx: mpsc::Sender<WsMessage>,
    pending: Arc<PendingRequests>,
    connected: Arc<AtomicBool>,
    /// Cooperative cancellation for the per-connection tasks: the immediate stop. Triggered by
    /// `shutdown()` (sync), and by the read task when reading ends (the peer's Close, a dead
    /// connection) or a close's deadline passes: the writer writes nothing after it.
    cancel: CancellationToken,
    /// Cancelled when the client is dropped: the read task stops serving and reads to the end.
    closing: CancellationToken,
    /// Holds a sender of the write queue, aborted with the client: kept, the writer would never
    /// see its queue close.
    _heartbeat_task: AbortOnDropHandle<()>,
}

impl WsClient {
    /// Connect to a TIDAL Connect device. Returns after WS handshake completes.
    pub async fn connect(
        address: &str,
        port: u16,
        disable_tls: bool,
        event_tx: mpsc::Sender<WsClientEvent>,
    ) -> anyhow::Result<Self> {
        let protocol = if disable_tls { "ws" } else { "wss" };
        let url = format!("{protocol}://{address}:{port}");

        let config = Some(super::capped(MAX_DEVICE_FRAME_BYTES));
        let handshake = async {
            if disable_tls {
                let (stream, _) =
                    tokio_tungstenite::connect_async_with_config(&url, config, false).await?;
                anyhow::Ok(stream)
            } else {
                let tls_config = super::tls::tidal_client_tls_config()?;
                let connector = tokio_tungstenite::Connector::Rustls(tls_config);
                let (stream, _) = tokio_tungstenite::connect_async_tls_with_config(
                    &url,
                    config,
                    false,
                    Some(connector),
                )
                .await?;
                Ok(stream)
            }
        };
        let ws_stream = tokio::time::timeout(DIAL_TIMEOUT, handshake)
            .await
            .map_err(|_| anyhow::anyhow!("Dial timed out after {}s", DIAL_TIMEOUT.as_secs()))??;

        let (write, read) = ws_stream.split();
        let budget = InboundBudget::new(DEVICE_INBOUND_BUDGET_BYTES, MAX_DEVICE_FRAME_BYTES)?;
        let connected = Arc::new(AtomicBool::new(true));
        let pending = Arc::new(PendingRequests::new());
        let (write_tx, write_rx) = mpsc::channel::<WsMessage>(WRITE_QUEUE_CAPACITY);
        let cancel = CancellationToken::new();
        let closing = CancellationToken::new();

        // Write task: forward mpsc -> WS sink, exit on cancel or when the queue closes.
        {
            let cancel = cancel.clone();
            tokio::spawn(super::writer::run(write, write_rx, cancel));
        }

        // Pong tracker for heartbeat
        let pong_received = Arc::new(AtomicBool::new(true));

        // Read task: WS stream -> dispatch, exit on cancel or when the client is dropped.
        {
            let pending = pending.clone();
            let event_tx = event_tx.clone();
            let connected = connected.clone();
            let pong_received = pong_received.clone();
            let cancel = cancel.clone();
            let closing = closing.clone();
            tokio::spawn(async move {
                read_task(
                    read,
                    pending,
                    event_tx,
                    budget,
                    connected,
                    pong_received,
                    cancel,
                    closing,
                )
                .await;
            });
        }

        // Heartbeat task. The shared `connected` flag doubles as the
        // heartbeat's alive check; when `shutdown()` clears it the loop
        // exits on its next tick. Dropping the client aborts it at once.
        let heartbeat_task = {
            let write_tx = write_tx.clone();
            let event_tx = event_tx.clone();
            let connected = connected.clone();
            let pong_received = pong_received.clone();
            AbortOnDropHandle::new(tokio::spawn(async move {
                super::heartbeat::run(write_tx, pong_received, connected, move || async move {
                    // The socket stays open, unlike on the server side: a close would suspend a
                    // TidaLunar receiver that comes back, and stop its music. The next connect, a
                    // disconnect that stops the cast or the end of reading closes it.
                    crate::vprintln!("[connect::ws] Ping timeout - connection lost");
                    let _ = event_tx.send(WsClientEvent::ConnectionLost).await;
                })
                .await;
            }))
        };

        crate::vprintln!("[connect::ws] Connected to {}", url);

        Ok(Self {
            write_tx,
            pending,
            connected,
            cancel,
            closing,
            _heartbeat_task: heartbeat_task,
        })
    }

    /// Registers `command` as a request and serializes it with its requestId.
    fn prepare(
        &self,
        mut command: serde_json::Value,
    ) -> Result<(PendingReply, WsMessage), SendError> {
        if !self.connected.load(Ordering::Relaxed) {
            return Err(SendError::NotConnected);
        }
        let (place, rx) = self
            .pending
            .register()
            .ok_or(SendError::Full(Full::Registry))?;
        command["requestId"] = serde_json::Value::from(place.id());
        let reply = PendingReply { rx, _place: place };
        // A failed serialization drops `reply`, which gives its place back.
        let msg = WsMessage::Text(serde_json::to_string(&command)?.into());
        Ok((reply, msg))
    }

    /// Send a command with a requestId and await the matching response (with timeout).
    pub async fn send_command(
        &self,
        command: serde_json::Value,
        timeout_dur: Duration,
    ) -> Result<serde_json::Value, SendError> {
        let (reply, msg) = self.prepare(command)?;
        self.enqueue_command(msg)?;
        reply.wait(timeout_dur).await
    }

    /// Puts a command on the write queue without waiting: the caller fixes its place on the wire
    /// in a critical section of its own and awaits the answer outside it. A full queue fails the
    /// command rather than blocking.
    pub fn queue_command(&self, command: serde_json::Value) -> Result<PendingReply, SendError> {
        let (reply, msg) = self.prepare(command)?;
        self.enqueue_command(msg)?;
        Ok(reply)
    }

    /// A command never waits for room: past the places kept for the heartbeat and the session end,
    /// the queue refuses it.
    fn enqueue_command(&self, msg: WsMessage) -> Result<(), SendError> {
        let mut places = self
            .write_tx
            .try_reserve_many(RESERVED_FRAMES + 1)
            .map_err(|e| match e {
                mpsc::error::TrySendError::Full(()) => SendError::Full(Full::Queue),
                mpsc::error::TrySendError::Closed(()) => SendError::Closed,
            })?;
        // One place carries the command; the rest are given back as `places` drops.
        let Some(place) = places.next() else {
            return Err(SendError::Full(Full::Queue));
        };
        place.send(msg);
        Ok(())
    }

    /// Puts a message without requestId on the write queue without waiting, as `queue_command`
    /// does.
    pub fn queue_raw(&self, message: serde_json::Value) -> Result<(), SendError> {
        self.try_enqueue(self.raw_frame(&message)?)
    }

    fn try_enqueue(&self, msg: WsMessage) -> Result<(), SendError> {
        self.write_tx.try_send(msg).map_err(|e| match e {
            mpsc::error::TrySendError::Full(_) => SendError::Full(Full::Queue),
            mpsc::error::TrySendError::Closed(_) => SendError::Closed,
        })
    }

    fn raw_frame(&self, message: &serde_json::Value) -> Result<WsMessage, SendError> {
        if !self.connected.load(Ordering::Relaxed) {
            return Err(SendError::NotConnected);
        }
        Ok(WsMessage::Text(serde_json::to_string(message)?.into()))
    }

    /// Send a message without requestId (fire-and-forget, e.g. startSession).
    pub async fn send_raw(&self, message: serde_json::Value) -> Result<(), SendError> {
        let msg = self.raw_frame(&message)?;
        self.write_tx
            .send(msg)
            .await
            .map_err(|_| SendError::Closed)?;
        Ok(())
    }

    /// Stops the connection at once. Sync, idempotent, Arc-compatible (`&self`).
    ///
    /// Flips `connected` (which the heartbeat observes as its alive flag),
    /// cancels the shared token for `read_loop`/`writer::run` to exit their
    /// `select!` arms, and fails any pending request waiters. What the write queue still
    /// holds is lost: dropping the last holder is the close that writes it first.
    pub fn shutdown(&self) {
        self.connected.store(false, Ordering::Relaxed);
        self.cancel.cancel();
        self.pending.fail_all();
        crate::vprintln!("[connect::ws] Disconnected");
    }

    pub fn is_connected(&self) -> bool {
        self.connected.load(Ordering::Relaxed)
    }
}

/// The last holder lets go: what is queued is written, then the Close. Sync and without a
/// runtime, as it runs wherever the last `Arc` falls, the way `OwnedDaemon` stops its daemon.
impl Drop for WsClient {
    fn drop(&mut self) {
        // The fields follow: with the sender and the heartbeat gone the writer runs to the end of its
        // queue and closes. The read task reads to the end, the deadline cutting what is left.
        self.closing.cancel();
        self.pending.fail_all();
    }
}

async fn read_task(
    mut read: WsRead,
    pending: Arc<PendingRequests>,
    event_tx: mpsc::Sender<WsClientEvent>,
    budget: InboundBudget,
    connected: Arc<AtomicBool>,
    pong_received: Arc<AtomicBool>,
    cancel: CancellationToken,
    closing: CancellationToken,
) {
    // `closing` preempts every await of the loop, its sends included: the events of a client
    // nobody holds are taken by no one.
    // `None`: the owner let go, and the close is ours.
    let end = tokio::select! {
        biased;
        _ = closing.cancelled() => None,
        end = read_loop(&mut read, &pending, &event_tx, &budget, &pong_received, &cancel) => Some(end),
    };
    connected.store(false, Ordering::Relaxed);
    pending.fail_all();
    let Some(end) = end else {
        // The Close the writer sends is answered by the peer's, or crosses a Close of its own that
        // reading on answers. A peer that never answers is cut at the deadline.
        let _ = tokio::time::timeout(CLOSE_DEADLINE, read_to_end(&mut read)).await;
        cancel.cancel();
        return;
    };
    // The end of reading frees a writer parked on a peer that stopped reading: after the peer's
    // Close or a dead connection nothing can be written (tungstenite `SendAfterClosing`).
    cancel.cancel();
    let _ = event_tx.send(WsClientEvent::ConnectionLost).await;
    // The reply to the peer's Close is the reader's to write, whatever became of the writer.
    answer_close(end, &mut read).await;
}

async fn read_loop(
    read: &mut WsRead,
    pending: &PendingRequests,
    event_tx: &mpsc::Sender<WsClientEvent>,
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
                None => return ReadEnd::Stopped,
            },
        };
        match result {
            Ok(WsMessage::Text(text)) => {
                // The share is taken before the parse: a consumer that falls behind parks the
                // reader on unparsed text. Raced with the token, as a stop must not wait on it.
                let held = tokio::select! {
                    biased;
                    _ = cancel.cancelled() => return ReadEnd::Stopped,
                    held = budget.take(text.len()) => match held {
                        Some(held) => held,
                        None => return ReadEnd::Stopped,
                    },
                };
                let Ok(frame) = serde_json::from_str::<serde_json::Value>(&text) else {
                    continue;
                };
                // A frame with the requestId of a pending request is its answer, its share given
                // back as it leaves; any other is forwarded as an event.
                let frame = match frame.get("requestId").and_then(|v| v.as_u64()) {
                    Some(request_id) => match pending.resolve(request_id as u32, frame) {
                        Resolution::Delivered => continue,
                        Resolution::Unclaimed(frame) => frame,
                    },
                    None => frame,
                };
                let bytes = text.len();
                let _ = event_tx
                    .send(WsClientEvent::Message { frame, bytes, held })
                    .await;
            }
            Ok(WsMessage::Pong(_)) => {
                pong_received.store(true, Ordering::Relaxed);
            }
            Ok(WsMessage::Close(_)) => return ReadEnd::PeerClosed,
            Err(e) => {
                let _ = event_tx.send(WsClientEvent::Error(e.to_string())).await;
                return ReadEnd::Stopped;
            }
            _ => {}
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/ws/client.rs"]
mod tests;
