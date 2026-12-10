pub(crate) mod budget;
pub(crate) mod client;
pub(crate) mod close;
pub(crate) mod heartbeat;
pub(crate) mod intake;
pub(crate) mod pending;
pub(crate) mod send_error;
pub(crate) mod server;
pub(crate) mod tls;
pub(crate) mod writer;

use tokio_tungstenite::tungstenite::protocol::WebSocketConfig;

/// The config of a socket whose inbound messages and frames are held to `max_bytes`. Every socket
/// of ours is opened through it; none falls back on tungstenite's 64 MiB by omission.
pub(crate) fn capped(max_bytes: usize) -> WebSocketConfig {
    WebSocketConfig::default()
        .max_message_size(Some(max_bytes))
        .max_frame_size(Some(max_bytes))
}
