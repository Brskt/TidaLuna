use std::collections::BTreeMap;
use std::sync::Arc;

use crate::connect::types::{MdnsDevice, SessionCommand, SessionNotification};
use crate::connect::ws::client::WsClient;
use crate::connect::ws::send_error::SendError;

/// What the page last heard of the device's player, as it heard it. It lives in the session and
/// ends with it: a `PLAYING` of a device the user left cannot survive to steer the next one.
#[derive(Default)]
pub(crate) struct DevicePlayback {
    pub(super) media: Option<serde_json::Value>,
    /// The fields of the last status, replaced whole by the next: one without `playerState` says
    /// the device is not playing, as TIDAL's controller reads it.
    pub(super) status: Option<BTreeMap<&'static str, serde_json::Value>>,
}

struct ActiveSession {
    session_id: String,
    device: MdnsDevice,
    joined: bool,
    /// Whether TIDAL was last told this session is connected: set where `SessionStarted` is
    /// returned, cleared where an end or a lost connection is. A session kept to resume is not live.
    live: bool,
}

pub(crate) enum ControllerSessionEvent {
    SessionStarted {
        session_id: String,
        device: MdnsDevice,
        joined: bool,
        /// The socket generation this start rides on: a session resumed on a new socket carries
        /// its old id; the id alone cannot tell a repeat announcement from a resume.
        connection: u64,
    },
    SessionEnded {
        suspended: bool,
    },
    SessionError {
        command: String,
        details: serde_json::Value,
    },
    ConnectionLost,
}

/// What became of an end session command put on the write queue.
pub(crate) enum EndQueue {
    Queued,
    /// The same end is queued on this socket already: a repeat tells the device nothing.
    AlreadyQueued,
    /// The frame could not be queued (full queue, socket down, or a command that did not serialize).
    Lost(SendError),
}

/// A session to move onto a new socket, live or kept after a loss or a suspension, as it stood when
/// the connect asked for it: the install only goes ahead if the session is still this one.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ResumePlan {
    pub(crate) session_id: String,
    connection: u64,
}

/// Controller-side session manager: tracks the session the device confirmed (started or resumed
/// by the connect that dialled it) and sends it endSession. It lives as long as that session: the
/// controller drops it when the session ends.
pub(crate) struct ControllerSession {
    current: ActiveSession,
    pub(crate) ws: Arc<WsClient>,
    /// The controller's `connection_gen` when `ws` was installed.
    pub(super) connection: u64,
    pub(super) playback: DevicePlayback,
    /// The ends queued on `ws`, one per `stopCasting` value. A looping disconnect would otherwise
    /// queue one per call, overrunning the places the write queue reserves for them.
    ends_queued: [bool; 2],
}

impl ControllerSession {
    /// The session the device started on `ws`, live, with the start TIDAL is owed.
    pub(super) fn started(
        ws: Arc<WsClient>,
        connection: u64,
        device: MdnsDevice,
        session_id: String,
        joined: bool,
    ) -> (Self, ControllerSessionEvent) {
        let event = ControllerSessionEvent::SessionStarted {
            session_id: session_id.clone(),
            device: device.clone(),
            joined,
            connection,
        };
        let session = Self {
            current: ActiveSession {
                session_id,
                device,
                joined,
                live: true,
            },
            ws,
            connection,
            playback: DevicePlayback::default(),
            ends_queued: [false; 2],
        };
        (session, event)
    }

    /// Moves the session onto `ws` at `connection` and forgets the queued ends: they were queued on
    /// the old socket, not this one.
    pub(super) fn move_to(&mut self, ws: Arc<WsClient>, connection: u64) {
        self.ws = ws;
        self.connection = connection;
        self.ends_queued = [false; 2];
    }

    /// Puts the end session command on the socket's write queue, in the caller's own step: nothing
    /// is spawned; the socket can be released right after, and the command is written before its
    /// Close.
    pub fn queue_end(&mut self, stop_casting: bool) -> EndQueue {
        let queued = &mut self.ends_queued[usize::from(stop_casting)];
        if *queued {
            return EndQueue::AlreadyQueued;
        }
        let cmd = SessionCommand::EndSession {
            session_id: self.current.session_id.clone(),
            stop_casting,
        };
        match serde_json::to_value(&cmd)
            .map_err(SendError::from)
            .and_then(|command| self.ws.queue_raw(command))
        {
            Ok(()) => {
                *queued = true;
                EndQueue::Queued
            }
            Err(e) => EndQueue::Lost(e),
        }
    }

    /// Handle a session notification from the device.
    /// Returns an event to propagate to the frontend, if applicable.
    pub fn handle_notification(
        &mut self,
        notification: &SessionNotification,
    ) -> Option<ControllerSessionEvent> {
        match notification {
            // Settled by the connect that sent the startSession, which announced it.
            SessionNotification::NotifySessionStarted { .. } => None,
            SessionNotification::NotifySessionEnded { suspended } => {
                // An end on our socket is ours (the device closes that socket next), and TIDAL
                // reads any end as a disconnect. The controller retires the socket, and with it
                // the session unless suspended.
                self.current.live = false;
                Some(ControllerSessionEvent::SessionEnded {
                    suspended: *suspended,
                })
            }
            // Settled by the connect that sent the resumeSession, which announced it.
            SessionNotification::NotifySessionResumed { .. } => None,
            SessionNotification::NotifySessionError {
                requested_command,
                details,
            } => Some(ControllerSessionEvent::SessionError {
                command: requested_command.clone(),
                details: details.clone(),
            }),
            SessionNotification::NotifySessionState { .. } => None,
        }
    }

    /// The device resumed the session on the current socket: the start TIDAL is owed, unless it
    /// holds the session live already. TIDAL's DEVICE_CONNECTED comes from a start alone.
    pub(super) fn resumed(&mut self) -> Option<ControllerSessionEvent> {
        let session = &mut self.current;
        session.joined = true;
        if session.live {
            return None;
        }
        session.live = true;
        Some(ControllerSessionEvent::SessionStarted {
            session_id: session.session_id.clone(),
            device: session.device.clone(),
            joined: true,
            connection: self.connection,
        })
    }

    /// Handle connection lost (ping timeout or WS close).
    pub fn handle_connection_lost(&mut self) -> Option<ControllerSessionEvent> {
        // Kept (the session may be resumable), though TIDAL reads the loss as a disconnect.
        self.current.live = false;
        Some(ControllerSessionEvent::ConnectionLost)
    }

    /// What TIDAL's `isConnected` says: a session it was told started or resumed and has not been
    /// told ended or lost since. A socket that died with its `ConnectionLost` still on the way
    /// already reads as gone.
    pub fn is_live(&self) -> bool {
        self.current.live && self.ws.is_connected()
    }

    /// Takes the session out of the live state. Whether it was live: when it was, TIDAL has to be
    /// told it ended, as nothing it sees would say so.
    pub(super) fn end_live(&mut self) -> bool {
        std::mem::replace(&mut self.current.live, false)
    }

    /// The plan for moving this session to a new socket of the device `fullname`: a session of
    /// that device has one, live or kept after a loss or a suspension.
    pub(super) fn resume_plan(&self, fullname: &str) -> Option<ResumePlan> {
        (self.current.device.fullname == fullname).then(|| ResumePlan {
            session_id: self.current.session_id.clone(),
            connection: self.connection,
        })
    }

    /// Whether this is still the session `plan` was made for, on `device`.
    pub(super) fn is_planned(&self, plan: &ResumePlan, device: &MdnsDevice) -> bool {
        self.connection == plan.connection
            && self.current.session_id == plan.session_id
            && self.current.device.fullname == device.fullname
    }

    /// The live session only: a page reload replays it as DEVICE_CONNECTED.
    pub fn session_info(&self) -> Option<(&str, &MdnsDevice, bool, u64)> {
        let s = &self.current;
        self.is_live()
            .then_some((s.session_id.as_str(), &s.device, s.joined, self.connection))
    }

    /// What the device said of its player, for the live session only, as `session_info` is: a
    /// session kept to resume reads empty until it is live again.
    pub fn playback(&self) -> Option<&DevicePlayback> {
        self.is_live().then_some(&self.playback)
    }
}
