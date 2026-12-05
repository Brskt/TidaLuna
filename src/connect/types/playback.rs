use serde::Serialize;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PbState {
    NoEngine,
    Preparing,
    Started,
    Completed,
    Stopped,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum PbPlayState {
    Playing,
    Paused,
}

/// Sent uppercase: TIDAL's controller compares `PLAYING` as is (`mediaManager.js`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub(crate) enum PlayerState {
    #[serde(rename = "IDLE")]
    Idle,
    #[serde(rename = "BUFFERING")]
    Buffering,
    #[serde(rename = "PAUSED")]
    Paused,
    #[serde(rename = "PLAYING")]
    Playing,
}

// Playback notifications (device/receiver -> controller/mobile)
#[derive(Serialize, Debug)]
#[serde(tag = "command", rename_all = "camelCase")]
pub(crate) enum PlaybackNotification {
    #[serde(rename = "notifyPlaybackError")]
    NotifyPlaybackError {
        #[serde(rename = "errorCode", skip_serializing_if = "Option::is_none")]
        error_code: Option<u32>,
        #[serde(rename = "statusCode", skip_serializing_if = "Option::is_none")]
        status_code: Option<String>,
    },
    #[serde(rename = "notifyRequestResult")]
    NotifyRequestResult {
        #[serde(rename = "requestId")]
        request_id: u64,
        #[serde(rename = "resultCode")]
        result_code: u32,
        #[serde(rename = "subCode", skip_serializing_if = "Option::is_none")]
        sub_code: Option<u32>,
    },
}

/// What the receiver makes of a controller's request, answered to it as `notifyRequestResult`.
/// The codes are the ones TIDAL's own receiver sends (TIDAL 2.43.2's `tidal_connect_application`).
#[must_use]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestResult {
    /// Not refused, whether or not the command changed anything.
    Done,
    /// Refused, and nothing done: the command acts on the controller's queue and none is
    /// loaded. TIDAL's receiver answers this in its IDLE state.
    NoQueue,
    /// Given up: the queue server turned the change down, or a newer change replaced it while
    /// it waited. TIDAL's receiver answers this when it cancels the queue's pending work.
    Cancelled,
}

impl RequestResult {
    pub(crate) fn answer(self, request_id: u64) -> PlaybackNotification {
        PlaybackNotification::NotifyRequestResult {
            request_id,
            result_code: match self {
                Self::Done => 0,
                Self::NoQueue => 1002,
                Self::Cancelled => 1003,
            },
            sub_code: None,
        }
    }
}
