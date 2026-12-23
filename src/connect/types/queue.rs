use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct QueueInfo {
    pub queue_id: String,
    pub repeat_mode: RepeatMode,
    pub shuffled: bool,
    pub max_after_size: u32,
    pub max_before_size: u32,
}

/// Sent as TIDAL's receiver sends it in a `queueInfo`: `OFF`, `ONE`, `ALL`. Read in the queue
/// server's lowercase too: TIDAL's desktop app relays that word as is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum RepeatMode {
    #[serde(alias = "NONE", alias = "off")]
    Off,
    #[serde(alias = "one")]
    One,
    #[serde(alias = "all")]
    All,
}

impl RepeatMode {
    /// A controller's word for a mode, read as TIDAL's receiver reads it: `ONE` and `ALL`, and
    /// anything else off.
    pub(crate) fn from_controller(word: &str) -> Self {
        match word {
            "ONE" => Self::One,
            "ALL" => Self::All,
            _ => Self::Off,
        }
    }

    /// The mode after this one on TIDAL's repeat button: off, all, one, then off again.
    pub(crate) fn next(self) -> Self {
        match self {
            Self::Off => Self::All,
            Self::All => Self::One,
            Self::One => Self::Off,
        }
    }

    /// The `repeat_mode` the queue server takes, lowercase as TIDAL's receiver sends it.
    pub(crate) fn queue_server_word(self) -> &'static str {
        match self {
            Self::Off => "off",
            Self::One => "one",
            Self::All => "all",
        }
    }
}

// Queue notifications (device/receiver -> controller/mobile)
#[derive(Serialize, Debug)]
#[serde(tag = "command", rename_all = "camelCase")]
#[expect(clippy::enum_variant_names)]
pub(crate) enum QueueNotification {
    #[serde(rename = "notifyQueueChanged")]
    NotifyQueueChanged {
        #[serde(rename = "queueInfo")]
        queue_info: QueueInfo,
    },
    #[serde(rename = "notifyQueueItemsChanged")]
    NotifyQueueItemsChanged {
        #[serde(rename = "queueInfo")]
        queue_info: QueueInfo,
        reason: Option<QueueChangeReason>,
    },
    #[serde(rename = "notifyContentServerError")]
    NotifyContentServerError(HttpFailure),
    #[serde(rename = "notifyQueueServerError")]
    NotifyQueueServerError(ServerFailure),
}

/// TIDAL's receiver codes for a server failure: 1012 when the server answered with a status,
/// 1011 when no request got an answer.
const ANSWERED_FAILURE_CODE: u16 = 1012;
const UNANSWERED_FAILURE_CODE: u16 = 1011;

/// A server body admitted as a `description`. TIDAL's controller `JSON.parse`s that field with no
/// guard and reads a `subStatus` from it: only a JSON object is ever sent.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Description(String);

impl Description {
    pub(crate) fn from_body(body: &str) -> Option<Self> {
        serde_json::from_str::<serde_json::Value>(body)
            .is_ok_and(|v| v.is_object())
            .then(|| Self(body.to_owned()))
    }
}

/// A failure the server answered with an HTTP status, sent as TIDAL's receiver sends it: 1012,
/// `details` with the status as `subCode`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "FailureWire")]
pub(crate) struct HttpFailure {
    status: u16,
    description: Option<Description>,
}

impl HttpFailure {
    pub(crate) fn new(status: u16, body: &str) -> Self {
        Self {
            status,
            description: Description::from_body(body),
        }
    }

    pub(crate) fn without_body(status: u16) -> Self {
        Self {
            status,
            description: None,
        }
    }
}

/// A queue server failure: with the status the server answered, or with none when no request got
/// an answer, which TIDAL's receiver sends as 1011 without `details`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(into = "FailureWire")]
pub(crate) enum ServerFailure {
    Http(HttpFailure),
    NoStatus,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FailureWire {
    error_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    details: Option<FailureDetails>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct FailureDetails {
    sub_code: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    description: Option<String>,
}

impl From<HttpFailure> for FailureWire {
    fn from(failure: HttpFailure) -> Self {
        Self {
            error_code: ANSWERED_FAILURE_CODE,
            details: Some(FailureDetails {
                sub_code: failure.status,
                description: failure.description.map(|d| d.0),
            }),
        }
    }
}

impl From<ServerFailure> for FailureWire {
    fn from(failure: ServerFailure) -> Self {
        match failure {
            ServerFailure::Http(http) => http.into(),
            ServerFailure::NoStatus => Self {
                error_code: UNANSWERED_FAILURE_CODE,
                details: None,
            },
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "SCREAMING_SNAKE_CASE")]
pub(crate) enum QueueChangeReason {
    RepeatModeChanged,
    ShuffleChanged,
    ItemDeleted,
    RefreshRequested,
}

/// Single item from the queue window response.
/// Fields use snake_case in the TIDAL API (not camelCase), hence explicit renames.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueueItem {
    #[serde(default)]
    pub active: Option<bool>,
    #[serde(default, rename = "duration_ms")]
    pub duration_ms: Option<u64>,
    #[serde(alias = "id")]
    pub item_id: String,
    pub media_id: String,
    #[serde(default)]
    pub metadata: Option<serde_json::Value>,
    #[serde(default, rename = "display_info")]
    pub display_info: Option<QueueItemDisplayInfo>,
    #[serde(default)]
    pub properties: Option<serde_json::Value>,
    #[serde(default)]
    pub gapless: Option<bool>,
    #[serde(default, rename = "custom_data")]
    pub custom_data: Option<serde_json::Value>,
    #[serde(default)]
    pub video: Option<bool>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(crate) struct QueueItemDisplayInfo {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "album_title")]
    pub album_title: Option<String>,
    #[serde(default)]
    pub artists: Option<serde_json::Value>,
    #[serde(default)]
    pub images: Option<serde_json::Value>,
    /// TIDAL's queue server gives a track's length here, not beside the item's ids.
    #[serde(default)]
    pub duration_ms: Option<u64>,
}
