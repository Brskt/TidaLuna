/// Why a frame for the device was not sent, or its answer did not come. All messages but the
/// registry's are the ones the renderer already read; `Full` maps to status 503, the rest to 500.
#[derive(Debug)]
pub(crate) enum SendError {
    NoSession,
    /// The socket is down.
    NotConnected,
    Serialize(String),
    Full(Full),
    /// The writer is gone.
    Closed,
    TimedOut,
    /// The connection closed before the answer came.
    Cancelled,
}

/// Which bound of a connection refused a command.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Full {
    /// The connection already has `MAX_IN_FLIGHT` requests awaiting their answers.
    Registry,
    /// The write queue is full. A command is refused earlier, once only the places kept for the
    /// heartbeat and the session end are left.
    Queue,
}

impl SendError {
    pub(crate) fn status(&self) -> i32 {
        match self {
            Self::Full(_) => 503,
            Self::NoSession
            | Self::NotConnected
            | Self::Serialize(_)
            | Self::Closed
            | Self::TimedOut
            | Self::Cancelled => 500,
        }
    }
}

impl std::fmt::Display for SendError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NoSession => f.write_str("Not connected"),
            Self::NotConnected => f.write_str("WebSocket not connected"),
            Self::Serialize(e) => f.write_str(e),
            Self::Full(Full::Registry) => f.write_str("Too many requests awaiting the device"),
            Self::Full(Full::Queue) => f.write_str("WebSocket write queue full"),
            Self::Closed => f.write_str("WebSocket write channel closed"),
            Self::TimedOut => f.write_str("Request timed out"),
            Self::Cancelled => f.write_str("Request cancelled (connection closed)"),
        }
    }
}

impl From<serde_json::Error> for SendError {
    fn from(e: serde_json::Error) -> Self {
        Self::Serialize(e.to_string())
    }
}
