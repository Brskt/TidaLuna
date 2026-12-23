//! Protocol types shared across the connect module.
//!
//! Split by domain to keep each file reviewable. Imports from outside
//! `connect::types` continue to work via the flat re-exports below.

pub(crate) mod auth;
pub(crate) mod device;
pub(crate) mod device_frame;
pub(crate) mod media;
pub(crate) mod playback;
pub(crate) mod queue;
pub(crate) mod session;

pub(crate) use auth::{
    AuthInfo, OAuthAuthInfo, OAuthFormParameters, OAuthParameters, OAuthServerInfo, ServerInfo,
};
pub(crate) use device::{DeviceType, MdnsDevice};
pub(crate) use device_frame::{
    DeviceText, Hearing, Notice, Payload, TextField, controller_notification,
    normalize_device_frame,
};
pub(crate) use media::{
    LoadSource, MediaInfo, MediaMetadata, NamedMedia, ResolvedStream, default_policy,
};
pub(crate) use playback::{
    Opening, PbPlayState, PbState, PlaybackNotification, PlayerState, RequestResult, position_ms,
};
pub(crate) use queue::{
    HttpFailure, QueueChangeReason, QueueInfo, QueueItem, QueueNotification, RepeatMode,
    ServerFailure,
};
pub(crate) use session::{SessionCommand, SessionNotification, SessionStatus};

pub(crate) struct ReceiverConfig {
    pub ws_port: u16,
    pub friendly_name: String,
    pub model_name: String,
}

impl Default for ReceiverConfig {
    fn default() -> Self {
        Self {
            ws_port: crate::connect::consts::WS_DEFAULT_PORT,
            friendly_name: format!(
                "TidaLunar: {}",
                gethostname::gethostname().to_string_lossy()
            ),
            model_name: "TidaLunar".to_string(),
        }
    }
}
