use std::collections::HashSet;

use super::outbox::Outbox;
use crate::connect::consts;
use crate::connect::types::SessionStatus;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReceiverSessionState {
    None,
    Active,
    Ended,
}

pub(crate) enum SessionNotifyEvent {
    Unicast {
        socket_id: u32,
        message: serde_json::Value,
    },
    /// The socket is closed once what was sent it before is written: sent after the notice that
    /// tells it the session is over, as TIDAL's receiver closes it.
    Close {
        socket_id: u32,
    },
    Internal(SessionInternalEvent),
}

/// How a session ended, as `notifySessionEnded` tells its phone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SessionEnd {
    /// Kept for a `resumeSession`.
    Suspended,
    /// Gone: no phone can resume it.
    Over,
}

pub(crate) enum SessionInternalEvent {
    SessionStarted { session_id: String },
    SessionEnded(SessionEnd),
}

/// A session this receiver ended on its own, and the phones that have to be told.
pub(crate) struct RevokedSession {
    pub(crate) sockets: Vec<u32>,
    pub(crate) notice: serde_json::Value,
}

/// Whether a socket speaks for the live session. TIDAL's receiver holds every new socket to
/// `startSession`, `resumeSession` and `endSession` until a session starts or resumes on it, and
/// drops anything else it sends without an answer: without that, any peer on the network drives
/// the phone's cast unseen.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Admission {
    /// One of the sockets the live session started or resumed on.
    Member,
    /// Any other: no session, a suspended one, or one held by other sockets.
    Outsider,
}

struct SessionData {
    session_id: String,
    /// Mutable status field - directly mutated, not via snapshot getter
    status: SessionStatus,
    connected_sockets: HashSet<u32>,
}

pub(crate) struct ReceiverSession {
    state: ReceiverSessionState,
    session: Option<SessionData>,
    outbox: Outbox,
}

impl ReceiverSession {
    pub fn new(outbox: Outbox) -> Self {
        Self {
            state: ReceiverSessionState::None,
            session: None,
            outbox,
        }
    }

    /// Read for each command as it is taken: a `startSession` or `resumeSession` adds its socket
    /// before the loop reads that socket's next message, so a command sent right behind one is
    /// a member's.
    pub fn admission(&self, socket_id: u32) -> Admission {
        match &self.session {
            Some(session)
                if self.state == ReceiverSessionState::Active
                    && session.connected_sockets.contains(&socket_id) =>
            {
                Admission::Member
            }
            _ => Admission::Outsider,
        }
    }

    /// The live session's id, `None` for a session suspended or over.
    pub fn live(&self) -> Option<&str> {
        self.session
            .as_ref()
            .filter(|_| self.state == ReceiverSessionState::Active)
            .map(|session| session.session_id.as_str())
    }

    /// The sockets the live session started or resumed on, in id order. Empty unless one is live.
    pub fn members(&self) -> Vec<u32> {
        match &self.session {
            Some(session) if self.state == ReceiverSessionState::Active => {
                let mut sockets: Vec<u32> = session.connected_sockets.iter().copied().collect();
                sockets.sort_unstable();
                sockets
            }
            _ => Vec::new(),
        }
    }

    /// Dispatch a session command from a mobile client.
    pub fn handle_command(&mut self, socket_id: u32, command: &str, payload: &serde_json::Value) {
        match command {
            "startSession" => self.proc_start_session(socket_id, payload),
            "resumeSession" => self.proc_resume_session(socket_id, payload),
            "endSession" => self.proc_end_session(socket_id, payload),
            _ => {
                crate::vprintln!("[connect::receiver::session] Unknown command: {}", command);
            }
        }
    }

    /// A WS client disconnected.
    pub fn handle_disconnect(&mut self, socket_id: u32) {
        if let Some(ref mut session) = self.session {
            session.connected_sockets.remove(&socket_id);

            // Not once the session is suspended or over: the close that follows its end reports
            // the socket gone, and the end is already told.
            if session.connected_sockets.is_empty() && self.state == ReceiverSessionState::Active {
                // Last client gone -> suspend session (keep for resume)
                self.handle_session_ended(true);
            }
        }
    }

    fn proc_start_session(&mut self, socket_id: u32, payload: &serde_json::Value) {
        // A new session replaces the one held, live or suspended, and its id with it: no phone
        // can resume the old one after this. Its other phones hear it is over and are closed, as
        // TIDAL's receiver tells each one; the starting socket keeps the connection it starts on.
        let replaced = self.session.as_ref().map(|old| {
            let mut displaced: Vec<u32> = old
                .connected_sockets
                .iter()
                .copied()
                .filter(|&socket| socket != socket_id)
                .collect();
            displaced.sort_unstable();
            (session_ended_notice(&old.session_id, false), displaced)
        });
        if let Some((notice, displaced)) = replaced {
            self.handle_session_ended(false);
            for socket in displaced {
                self.tell_ended(socket, &notice, true);
            }
        }

        let app_id = payload
            .get("appId")
            .and_then(|v| v.as_str())
            .unwrap_or(consts::SESSION_APP_ID)
            .to_string();
        let app_name = payload
            .get("appName")
            .and_then(|v| v.as_str())
            .unwrap_or(consts::SESSION_APP_NAME)
            .to_string();
        let credential = payload
            .get("sessionCredential")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string());

        let session_id = match generate_session_id() {
            Some(id) => id,
            None => {
                self.send_session_error(socket_id, "startSession", "RNG unavailable");
                return;
            }
        };

        let mut sockets = HashSet::new();
        sockets.insert(socket_id);

        crate::vprintln!(
            "[connect::session] Start session: id={}, app={}:{}, cred={}",
            session_id,
            app_id,
            app_name,
            credential.is_some()
        );

        self.session = Some(SessionData {
            session_id: session_id.clone(),
            status: SessionStatus::Active,
            connected_sockets: sockets,
        });
        self.state = ReceiverSessionState::Active;

        // Notify the client
        let notify = serde_json::json!({
            "command": "notifySessionStarted",
            "sessionId": session_id,
            "joined": false,
        });
        self.outbox.push(SessionNotifyEvent::Unicast {
            socket_id,
            message: notify,
        });

        // Notify internal services
        self.outbox.push(SessionNotifyEvent::Internal(
            SessionInternalEvent::SessionStarted { session_id },
        ));
    }

    fn proc_resume_session(&mut self, socket_id: u32, payload: &serde_json::Value) {
        let requested_sid = payload
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or_default();

        match self.state {
            ReceiverSessionState::Active => {
                if let Some(ref mut session) = self.session {
                    if session.session_id == requested_sid {
                        session.connected_sockets.insert(socket_id);
                        let notify = serde_json::json!({
                            "command": "notifySessionResumed",
                            "sessionId": session.session_id,
                        });
                        self.outbox.push(SessionNotifyEvent::Unicast {
                            socket_id,
                            message: notify,
                        });
                    } else {
                        self.send_session_error(socket_id, "resumeSession", "Invalid SessionId");
                    }
                }
            }
            ReceiverSessionState::Ended => {
                // Allow resume of suspended session
                if let Some(ref mut session) = self.session
                    && session.session_id == requested_sid
                    && session.status == SessionStatus::Suspended
                {
                    session.status = SessionStatus::Active;
                    session.connected_sockets.insert(socket_id);
                    self.state = ReceiverSessionState::Active;

                    let sid = session.session_id.clone();
                    let notify = serde_json::json!({
                        "command": "notifySessionResumed",
                        "sessionId": sid,
                    });
                    self.outbox.push(SessionNotifyEvent::Unicast {
                        socket_id,
                        message: notify,
                    });
                    self.outbox.push(SessionNotifyEvent::Internal(
                        SessionInternalEvent::SessionStarted { session_id: sid },
                    ));
                    return;
                }
                self.send_session_error(socket_id, "resumeSession", "Session ended");
            }
            ReceiverSessionState::None => {
                self.send_session_error(socket_id, "resumeSession", "No Session");
            }
        }
    }

    fn proc_end_session(&mut self, socket_id: u32, payload: &serde_json::Value) {
        let stop_casting = payload
            .get("stopCasting")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);

        if self.state != ReceiverSessionState::Active {
            self.send_session_error(socket_id, "endSession", "No active session");
            return;
        }

        // Open to every socket: only one that names the session ends it, as TIDAL's receiver
        // checks; a peer that never heard its id cannot end another phone's session.
        let requested_sid = payload
            .get("sessionId")
            .and_then(|v| v.as_str())
            .unwrap_or_default();
        let Some(session_id) = self
            .session
            .as_ref()
            .map(|s| s.session_id.clone())
            .filter(|id| id == requested_sid)
        else {
            self.send_session_error(socket_id, "endSession", "Invalid SessionId");
            return;
        };

        // The notice carries the session id, and resumes it only when `suspended` is true; it goes
        // to the sockets holding the session and to the one that ended it, as TIDAL's receiver
        // tells the socket in context. A peer that merely holds a connection never hears it.
        let mut hearers = self.members();
        if !hearers.contains(&socket_id) {
            hearers.push(socket_id);
        }

        // suspended = !stopCasting (if stopCasting=true -> clean end, not suspended)
        self.handle_session_ended(!stop_casting);

        // Closed behind the notice: every socket that heard a session end for good, only the one
        // that leaves when it is suspended.
        let notify = session_ended_notice(&session_id, !stop_casting);
        for hearer in hearers {
            self.tell_ended(hearer, &notify, stop_casting || hearer == socket_id);
        }
    }

    /// Ends the live session because this PC takes its player back. Over, not suspended: its phones
    /// are told and closed as by a new session, and none can resume it.
    pub fn end_from_host(&mut self) {
        let Some(notice) = self.live().map(|id| session_ended_notice(id, false)) else {
            return;
        };
        let members = self.members();
        self.handle_session_ended(false);
        for socket_id in members {
            self.tell_ended(socket_id, &notice, true);
        }
    }

    /// `notice` to `socket_id`, then, with `close`, the socket closed behind it, as TIDAL's
    /// receiver does (`notifyEndedAndClose`).
    fn tell_ended(&self, socket_id: u32, notice: &serde_json::Value, close: bool) {
        self.outbox.push(SessionNotifyEvent::Unicast {
            socket_id,
            message: notice.clone(),
        });
        if close {
            self.outbox.push(SessionNotifyEvent::Close { socket_id });
        }
    }

    /// End the live session from this side, because the receiver is going away (switched off,
    /// or the app quitting). TIDAL's own receiver does this on a host `revokeResources` while
    /// casting: each of the session's sockets hears `notifySessionEnded` with `suspended: false`,
    /// then is closed. Not suspended, since nothing is left here to resume it. `None` when no
    /// session is live: a suspended one's phones are left on `suspended: true`, or it has none.
    pub fn revoke(&mut self) -> Option<RevokedSession> {
        if self.state != ReceiverSessionState::Active {
            return None;
        }
        let session = self.session.take()?;
        self.state = ReceiverSessionState::Ended;
        Some(RevokedSession {
            sockets: session.connected_sockets.into_iter().collect(),
            notice: session_ended_notice(&session.session_id, false),
        })
    }

    /// Transition to Ended state.
    /// If suspended=true, keep the session for possible resume.
    /// Handle double-close correctly (idempotent).
    fn handle_session_ended(&mut self, suspended: bool) {
        if let Some(ref mut session) = self.session {
            if session.status == SessionStatus::Suspended && !suspended {
                // Already suspended, now a real end -> clear
                self.session = None;
            } else if suspended {
                session.status = SessionStatus::Suspended;
                // Session kept for resume
            } else {
                self.session = None;
            }
        }

        self.state = ReceiverSessionState::Ended;
        // Only a suspension keeps the session.
        let end = if self.session.is_some() {
            SessionEnd::Suspended
        } else {
            SessionEnd::Over
        };

        self.outbox.push(SessionNotifyEvent::Internal(
            SessionInternalEvent::SessionEnded(end),
        ));
    }

    fn send_session_error(&self, socket_id: u32, command: &str, error: &str) {
        let msg = serde_json::json!({
            "command": "notifySessionError",
            "requestedCommand": command,
            "error": error,
        });
        self.outbox.push(SessionNotifyEvent::Unicast {
            socket_id,
            message: msg,
        });
    }
}

/// `suspended` tells the phone whether the session can still be resumed on this receiver.
fn session_ended_notice(session_id: &str, suspended: bool) -> serde_json::Value {
    serde_json::json!({
        "command": "notifySessionEnded",
        "sessionId": session_id,
        "suspended": suspended,
    })
}

/// Generate a UUID v4 session ID, or `None` if the system RNG is unavailable.
fn generate_session_id() -> Option<String> {
    generate_session_id_with(|buf| match getrandom::fill(buf) {
        Ok(()) => true,
        Err(e) => {
            crate::vprintln!("[connect::session] session-id entropy failure: {e}");
            false
        }
    })
}

/// `fill` returns true on success; entropy source is injected for testing.
fn generate_session_id_with(fill: impl FnOnce(&mut [u8]) -> bool) -> Option<String> {
    let mut bytes = [0u8; 16];
    if !fill(&mut bytes) {
        return None;
    }
    Some(format!(
        "{:08x}-{:04x}-{:04x}-{:04x}-{:012x}",
        u32::from_be_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]),
        u16::from_be_bytes([bytes[4], bytes[5]]),
        (u16::from_be_bytes([bytes[6], bytes[7]]) & 0x0fff) | 0x4000,
        (u16::from_be_bytes([bytes[8], bytes[9]]) & 0x3fff) | 0x8000,
        u64::from_be_bytes([
            0, 0, bytes[10], bytes[11], bytes[12], bytes[13], bytes[14], bytes[15]
        ]),
    ))
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/receiver/session.rs"]
mod tests;
