use std::borrow::Cow;
use std::num::NonZeroU32;

use serde::{Deserialize, Serialize};

/// A track as a controller or the queue server names it: identity, display data, and its
/// `customData`, announced back as named. Where to fetch it is never in here. This receiver
/// resolves that itself, leaving a peer no way to point it at what to download.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct NamedMedia {
    pub item_id: String,
    pub media_id: String,
    #[serde(default)]
    pub metadata: Option<MediaMetadata>,
    #[serde(default)]
    pub custom_data: Option<serde_json::Value>,
    #[serde(default)]
    pub media_type: i32,
    #[serde(default = "default_policy")]
    pub policy: serde_json::Value,
}

/// Where this receiver loads a track it resolved. Kept beside the `MediaInfo`, never in it: the
/// track goes on the wire and to the page, the signed urls and the key go to the player alone.
pub(crate) enum LoadSource {
    /// One stream (BTS), its key empty when the stream is clear.
    Direct(crate::state::StreamSource),
    /// The init segment, then every media segment, in the codec `format` names.
    Dash {
        init_url: String,
        segments: Vec<String>,
        format: String,
    },
}

impl From<NamedMedia> for MediaInfo {
    fn from(named: NamedMedia) -> Self {
        Self {
            item_id: named.item_id,
            media_id: named.media_id,
            stream_type: None,
            metadata: named.metadata,
            custom_data: named.custom_data,
            media_type: named.media_type,
            policy: named.policy,
            stream: None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaInfo {
    pub item_id: String,
    pub media_id: String,
    #[serde(default)]
    pub stream_type: Option<String>,
    #[serde(default)]
    pub metadata: Option<MediaMetadata>,
    #[serde(default)]
    pub custom_data: Option<serde_json::Value>,
    #[serde(default)]
    pub media_type: i32,
    #[serde(default = "default_policy")]
    pub policy: serde_json::Value,
    /// What the `playbackinfo` answer said about the stream this receiver resolved. Never on the
    /// wire to a controller; `page_payload` hands it to the page alone.
    #[serde(skip)]
    pub stream: Option<ResolvedStream>,
}

/// The format of the stream a receiver resolved, as TIDAL's own `playbackinfo` answer names it:
/// the quality the controller asked for is a request, this is what came back and plays. A field
/// the answer omitted stays absent, and so does a zero (TIDAL's mark of an unknown format).
#[derive(Debug, Clone, Default, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct ResolvedStream {
    pub audio_quality: Option<String>,
    pub audio_mode: Option<String>,
    pub bit_depth: Option<NonZeroU32>,
    pub sample_rate: Option<NonZeroU32>,
}

impl ResolvedStream {
    pub(crate) fn from_playbackinfo(body: &serde_json::Value) -> Self {
        let number = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_u64)
                .and_then(|n| u32::try_from(n).ok())
                .and_then(NonZeroU32::new)
        };
        let text = |key: &str| {
            body.get(key)
                .and_then(serde_json::Value::as_str)
                .map(str::to_owned)
        };
        Self {
            audio_quality: text("audioQuality"),
            audio_mode: text("audioMode"),
            bit_depth: number("bitDepth"),
            sample_rate: number("sampleRate"),
        }
    }

    /// The format a DASH manifest states, ahead of the answer's own fields: TIDAL's page reads a
    /// DASH track's format off its manifest and never off the answer.
    pub(crate) fn stated_by_manifest(
        self,
        bit_depth: Option<NonZeroU32>,
        sample_rate: Option<NonZeroU32>,
    ) -> Self {
        Self {
            bit_depth: bit_depth.or(self.bit_depth),
            sample_rate: sample_rate.or(self.sample_rate),
            ..self
        }
    }
}

/// A track as `notifyMediaChanged` announces it: what the controller named, `srcUrl` always empty.
/// Listed field by field, which keeps anything unwritten off the wire.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct Announced<'a> {
    item_id: &'a str,
    media_id: &'a str,
    src_url: &'static str,
    stream_type: Option<&'a str>,
    /// Never null: TIDAL's page reads the length off it and throws on a null one.
    metadata: Cow<'a, MediaMetadata>,
    /// JSON text: TIDAL's controller parses it without a guard.
    custom_data: String,
    media_type: i32,
    policy: &'a serde_json::Value,
}

/// A peer's `customData` as JSON text. Text that does not parse is announced as `{}`, since the
/// controller would throw on it; an empty one goes as is, read as absent.
fn announced_custom_data(custom_data: Option<&serde_json::Value>) -> String {
    match custom_data {
        Some(serde_json::Value::String(text))
            if text.is_empty() || serde_json::from_str::<serde::de::IgnoredAny>(text).is_ok() =>
        {
            text.clone()
        }
        Some(serde_json::Value::String(_)) | None => "{}".to_string(),
        Some(value) => value.to_string(),
    }
}

/// A peer's `customData` with the format of the stream that plays written over it: TIDAL's page
/// shows a cast track's quality from these fields alone, and LOW when they are missing. What the
/// peer sent besides is kept when it is an object; anything else has no field to keep.
fn announced_with_stream(
    custom_data: Option<&serde_json::Value>,
    stream: &ResolvedStream,
) -> String {
    let mut fields = match custom_data {
        Some(serde_json::Value::Object(fields)) => fields.clone(),
        Some(serde_json::Value::String(text)) => serde_json::from_str(text).unwrap_or_default(),
        _ => serde_json::Map::new(),
    };
    if let Ok(serde_json::Value::Object(format)) = serde_json::to_value(stream) {
        fields.extend(format.into_iter().filter(|(_, value)| !value.is_null()));
    }
    serde_json::Value::Object(fields).to_string()
}

impl MediaInfo {
    pub(crate) fn announcement(&self) -> Announced<'_> {
        let metadata = match &self.metadata {
            Some(metadata) => Cow::Borrowed(metadata),
            None => Cow::Owned(MediaMetadata {
                title: Some("Unknown".to_string()),
                album_title: None,
                artists: None,
                duration: None,
                images: None,
            }),
        };
        Announced {
            item_id: &self.item_id,
            media_id: &self.media_id,
            src_url: "",
            stream_type: self.stream_type.as_deref(),
            metadata,
            custom_data: match &self.stream {
                Some(stream) => announced_with_stream(self.custom_data.as_ref(), stream),
                None => announced_custom_data(self.custom_data.as_ref()),
            },
            media_type: self.media_type,
            policy: &self.policy,
        }
    }

    /// The announcement the local page receives: the track as the controller sees it, plus the
    /// stream resolved for it (`null` when the resolution failed). Both travel in one payload.
    /// A format cannot then be matched to another track than the one it was resolved for.
    pub(crate) fn page_payload(&self) -> serde_json::Value {
        let mut payload = serde_json::to_value(self).unwrap_or(serde_json::Value::Null);
        if let Some(object) = payload.as_object_mut() {
            object.insert(
                "stream".to_string(),
                serde_json::to_value(&self.stream).unwrap_or(serde_json::Value::Null),
            );
        }
        payload
    }

    /// The controller's id for this track, absent when it names nothing. The wire field is a
    /// required `String` with no floor of its own; a controller that sends `""` would mint an
    /// id equal to the next blank one and lend one track's length to another.
    pub(crate) fn track_id(&self) -> Option<String> {
        crate::util::metadata::trimmed_non_empty(&self.media_id)
    }
}

pub(crate) fn default_policy() -> serde_json::Value {
    serde_json::json!({"canNext": true, "canPrevious": true})
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub(crate) struct MediaMetadata {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, alias = "albumTitle", alias = "albumName")]
    pub album_title: Option<String>,
    #[serde(default)]
    pub artists: Option<serde_json::Value>,
    #[serde(default)]
    pub duration: Option<u64>,
    #[serde(default)]
    pub images: Option<serde_json::Value>,
}
