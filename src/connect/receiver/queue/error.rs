//! Errors raised by the queue subsystem.

use crate::connect::types::{HttpFailure, ServerFailure};

#[derive(Debug, Clone)]
pub(crate) enum QueueError {
    /// No server info configured (content_server/queue_server is None).
    NoServer,
    /// The peer-supplied server URL is not an https TIDAL host of the kind the request needs; the
    /// receiver refuses to attach its token to an untrusted destination.
    UntrustedServer,
    /// A peer-supplied id would not stay one path segment; the index of the refused segment.
    RefusedSegment(usize),
    /// A redirect left the hosts of the request's kind.
    RedirectRefused,
    /// HTTP network error (transport failure, timeout, DNS, etc.).
    Network(String),
    /// HTTP responded with a non-success status other than 401.
    HttpStatus(u16),
    /// 401: the request waits for the controller's next token. The body goes to the controller
    /// alone, never to a log.
    TokenExpired { body: String },
    /// Failed to parse JSON response.
    InvalidResponse(String),
}

impl std::fmt::Display for QueueError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            QueueError::NoServer => f.write_str("no server configured"),
            QueueError::UntrustedServer => f.write_str("untrusted server url"),
            QueueError::RefusedSegment(index) => write!(f, "refused path segment {index}"),
            QueueError::RedirectRefused => f.write_str("redirect refused"),
            QueueError::Network(e) => write!(f, "network: {e}"),
            QueueError::HttpStatus(s) => write!(f, "HTTP {s}"),
            QueueError::TokenExpired { .. } => f.write_str("token expired (401)"),
            QueueError::InvalidResponse(e) => write!(f, "invalid response: {e}"),
        }
    }
}

impl std::error::Error for QueueError {}

/// What a controller is told of a failed queue request: the status the server answered, or none
/// when no request got an answer. Exhaustive, to class a new error rather than send it as 1011.
impl From<&QueueError> for ServerFailure {
    fn from(error: &QueueError) -> Self {
        match error {
            QueueError::HttpStatus(status) => Self::Http(HttpFailure::without_body(*status)),
            QueueError::TokenExpired { body } => Self::Http(HttpFailure::new(401, body)),
            QueueError::NoServer
            | QueueError::UntrustedServer
            | QueueError::RefusedSegment(_)
            | QueueError::RedirectRefused
            | QueueError::Network(_)
            | QueueError::InvalidResponse(_) => Self::NoStatus,
        }
    }
}
