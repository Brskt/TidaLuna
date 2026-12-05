//! Pure media resolution helpers.
//!
//! Functions in this module do not access `QueueManager` state. They either
//! name the track a `QueueItem` stands for (fully deterministic) or
//! resolve a `media_id` to a streaming URL by calling the TIDAL
//! `playbackinfo` endpoint (HTTP, but stateless aside from the `reqwest`
//! client and the content-server config passed in as arguments).
//!
//! Keeping these responsibilities outside the façade means the queue state
//! machine never needs to reason about DASH/BTS manifest parsing, and the
//! resolution logic is trivially unit-testable against synthesised inputs.

use std::num::NonZeroU32;

use base64::Engine as _;

use crate::connect::consts;
use crate::connect::types::{
    LoadSource, MediaInfo, MediaMetadata, NamedMedia, QueueItem, ResolvedStream, ServerInfo,
};

use super::QueueError;
use super::http::{ConnectHttp, ConnectRoot, resolve_auth_header, send_error};

/// Cloud-queue items often carry richer data in `display_info` than in `metadata`; we
/// fill the metadata from display_info whenever the primary field is
/// missing. The length also comes from the item's own top-level field,
/// which window items carry without any `display_info` beside it.
pub(super) fn queue_item_to_named(item: &QueueItem) -> NamedMedia {
    let mut metadata: Option<MediaMetadata> = item
        .metadata
        .as_ref()
        .and_then(|m| serde_json::from_value(m.clone()).ok());

    // Resolved before the block below rather than inside it. `duration_ms` sits at the item's
    // own top level and nothing else gates it, but its only reader used to be an `.or()` within
    // the `display_info` branch; an item carrying a length and no display info lost it.
    let duration = item
        .display_info
        .as_ref()
        .and_then(|di| di.duration)
        .or(item.duration_ms);

    if item.display_info.is_some() || duration.is_some() {
        let md = metadata.get_or_insert(MediaMetadata {
            title: None,
            album_title: None,
            artists: None,
            duration: None,
            images: None,
        });
        if let Some(ref di) = item.display_info {
            if md.title.is_none() {
                md.title = di.title.clone();
            }
            if md.album_title.is_none() {
                md.album_title = di.album_title.clone();
            }
            if md.artists.is_none() {
                md.artists = di.artists.clone();
            }
            if md.images.is_none() {
                md.images = di.images.clone();
            }
        }
        if md.duration.is_none() {
            md.duration = duration;
        }
    }

    NamedMedia {
        item_id: item.item_id.clone(),
        media_id: item.media_id.clone(),
        metadata,
        custom_data: item.custom_data.clone(),
        media_type: 0,
        policy: crate::connect::types::default_policy(),
    }
}

/// What came of resolving a named track. The media travels in every case: a refusal still has
/// to reach the playback, which stops the previous track and tells the controller.
pub(super) enum Resolution {
    /// Where to load the track, from TIDAL's own answer, with the track whose `stream` it sets.
    Resolved {
        media: MediaInfo,
        source: LoadSource,
    },
    /// `playbackinfo` answered 401: the track waits for the controller's next token. `body` is
    /// TIDAL's answer, for the controller to read the expiry from.
    TokenExpired { media: MediaInfo, body: String },
    /// Anything else. Never a fallback onto a url the peer named: there is none to fall back on.
    Refused(MediaInfo),
}

enum Unresolvable {
    TokenExpired(String),
    Refused,
}

/// What a `playbackinfo` status says of the track.
pub(super) enum StatusVerdict {
    Answered,
    /// The controller renews a 401's token, then sends it in `updateServerInfo`.
    TokenExpired,
    Refused,
}

impl StatusVerdict {
    pub(super) fn of(status: reqwest::StatusCode) -> Self {
        if status.is_success() {
            Self::Answered
        } else if status == reqwest::StatusCode::UNAUTHORIZED {
            Self::TokenExpired
        } else {
            Self::Refused
        }
    }
}

/// Resolve a named track to a streaming url via the TIDAL `playbackinfo` endpoint, always: a
/// peer names the track and never where to fetch it.
pub(super) async fn resolve_media_url(
    http: &ConnectHttp,
    content_server: Option<&ServerInfo>,
    named: &NamedMedia,
) -> Resolution {
    let mut media = MediaInfo::from(named.clone());
    match fetch_stream(http, content_server, &mut media).await {
        Ok(source) => Resolution::Resolved { media, source },
        Err(Unresolvable::Refused) => Resolution::Refused(media),
        Err(Unresolvable::TokenExpired(body)) => Resolution::TokenExpired { media, body },
    }
}

/// Where to load the track. Fills `stream_type`, `stream`, and the length a DASH manifest
/// gives; a manifest that yields no url refuses the track.
async fn fetch_stream(
    http: &ConnectHttp,
    content_server: Option<&ServerInfo>,
    media: &mut MediaInfo,
) -> Result<LoadSource, Unresolvable> {
    let cs = match content_server {
        Some(s) => s,
        None => {
            crate::vprintln!("[connect::queue] No content server for media resolution");
            return Err(Unresolvable::Refused);
        }
    };

    let auth_header = resolve_auth_header(cs);
    let quality = cs
        .query_parameters
        .get("audioquality")
        .and_then(|v| v.as_str())
        .unwrap_or("HI_RES_LOSSLESS");

    let query = [
        ("audioquality", quality),
        ("playbackmode", "STREAM"),
        ("assetpresentation", "FULL"),
    ];
    let target = match ConnectRoot::admit_logged(&cs.server_url)
        .and_then(|root| root.url(&["tracks", &media.media_id, "playbackinfo"], &query))
    {
        Ok(target) => target,
        // Neither the URL nor the id is logged; a refused segment is named by its index.
        Err(e) => {
            crate::verr!("[connect::queue] playbackinfo refused: {e}");
            return Err(Unresolvable::Refused);
        }
    };

    crate::vprintln!(
        "[connect::queue] Resolving media {} via {}",
        media.media_id,
        target.url
    );

    let resp = match http
        .get(&target)
        .header("Authorization", &auth_header)
        .timeout(std::time::Duration::from_secs(consts::HTTP_TIMEOUT_SECS))
        .send()
        .await
        .map_err(send_error)
    {
        Ok(r) => match StatusVerdict::of(r.status()) {
            StatusVerdict::Answered => r,
            StatusVerdict::TokenExpired => {
                crate::vprintln!("[connect::queue] playbackinfo 401, waiting for updateServerInfo");
                // The body goes to the controller alone, never to the log.
                return Err(Unresolvable::TokenExpired(
                    r.text().await.unwrap_or_default(),
                ));
            }
            StatusVerdict::Refused => {
                crate::vprintln!("[connect::queue] playbackinfo HTTP {}", r.status());
                return Err(Unresolvable::Refused);
            }
        },
        Err(QueueError::RedirectRefused) => {
            crate::verr!("[connect::queue] playbackinfo refused: redirect left the service hosts");
            return Err(Unresolvable::Refused);
        }
        Err(e) => {
            crate::vprintln!("[connect::queue] playbackinfo request failed: {}", e);
            return Err(Unresolvable::Refused);
        }
    };

    let body: serde_json::Value = match resp.json().await {
        Ok(v) => v,
        Err(e) => {
            crate::vprintln!("[connect::queue] playbackinfo parse failed: {}", e);
            return Err(Unresolvable::Refused);
        }
    };

    let manifest_b64 = match body.get("manifest").and_then(|v| v.as_str()) {
        Some(m) => m,
        None => {
            crate::vprintln!("[connect::queue] playbackinfo: no manifest field");
            return Err(Unresolvable::Refused);
        }
    };

    let manifest_mime = body
        .get("manifestMimeType")
        .and_then(|v| v.as_str())
        .unwrap_or("");

    let manifest_bytes = match base64::engine::general_purpose::STANDARD.decode(manifest_b64) {
        Ok(b) => b,
        Err(e) => {
            crate::vprintln!("[connect::queue] manifest base64 decode failed: {}", e);
            return Err(Unresolvable::Refused);
        }
    };

    let parsed = if manifest_mime == "application/dash+xml" {
        parse_dash_manifest(&manifest_bytes)
    } else {
        // BTS/JSON manifest (FLAC, lossless)
        parse_bts_manifest(&manifest_bytes)
    };
    let Some(parsed) = parsed else {
        return Err(Unresolvable::Refused);
    };
    media.stream_type = parsed.codec;
    if let Some(duration_ms) = parsed.duration_ms
        && let Some(metadata) = media.metadata.as_mut()
        && metadata.duration.is_none()
    {
        metadata.duration = Some(duration_ms);
    }
    media.stream = Some(
        ResolvedStream::from_playbackinfo(&body)
            .stated_by_manifest(parsed.bit_depth, parsed.sample_rate),
    );
    Ok(parsed.source)
}

struct ParsedManifest {
    source: LoadSource,
    /// The codec without its profile, which the track announces as its stream type.
    codec: Option<String>,
    duration_ms: Option<u64>,
    /// The format the manifest itself states, which only a DASH one does.
    bit_depth: Option<NonZeroU32>,
    sample_rate: Option<NonZeroU32>,
}

/// The codec a manifest names, without its profile (`mp4a.40.2` is `mp4a`).
fn base_codec(codecs: &str) -> String {
    codecs.split('.').next().unwrap_or(codecs).to_string()
}

/// A DASH MPD manifest: the init segment, every media segment, the codec and the length.
fn parse_dash_manifest(manifest_bytes: &[u8]) -> Option<ParsedManifest> {
    let manifest_str = String::from_utf8_lossy(manifest_bytes).to_string();
    crate::vprintln!(
        "[connect::queue] DASH manifest ({} bytes)",
        manifest_str.len()
    );
    match crate::player::dash::parse_dash_mpd(&manifest_str) {
        Ok(dash) => {
            crate::vprintln!(
                "[connect::queue] DASH resolved: {} segments",
                dash.segment_urls.len()
            );
            let format = base_codec(&dash.codec);
            Some(ParsedManifest {
                codec: Some(format.clone()),
                duration_ms: dash.duration_secs.map(|secs| (secs * 1000.0) as u64),
                bit_depth: dash.bit_depth.and_then(NonZeroU32::new),
                sample_rate: dash.sample_rate.and_then(NonZeroU32::new),
                source: LoadSource::Dash {
                    init_url: dash.init_url,
                    segments: dash.segment_urls,
                    format,
                },
            })
        }
        Err(e) => {
            // Ungated: the track never starts, and nothing in the Connect protocol carries that
            // refusal back to the controller. The log is the only channel, and a gated line
            // would leave the default config without one.
            crate::verr!(
                "[connect::queue] DASH parse failed, track will not load: {}",
                e
            );
            None
        }
    }
}

/// A BTS JSON manifest (FLAC/lossless): its first url, the codec and the key, empty for a clear
/// stream.
fn parse_bts_manifest(manifest_bytes: &[u8]) -> Option<ParsedManifest> {
    let manifest: serde_json::Value = match serde_json::from_slice(manifest_bytes) {
        Ok(v) => v,
        Err(e) => {
            crate::vprintln!("[connect::queue] manifest JSON parse failed: {}", e);
            return None;
        }
    };

    let url = manifest
        .get("urls")
        .and_then(|v| v.as_array())
        .and_then(|urls| urls.first())
        .and_then(|v| v.as_str())?;
    crate::vprintln!(
        "[connect::queue] Resolved: {}",
        crate::util::redact_url_query(url)
    );
    let codec = manifest
        .get("codecs")
        .and_then(|v| v.as_str())
        .map(base_codec);
    let key = manifest
        .get("keyId")
        .and_then(|v| v.as_str())
        .unwrap_or_default();
    Some(ParsedManifest {
        source: LoadSource::Direct(crate::state::StreamSource {
            url: url.to_string(),
            format: codec.clone().unwrap_or_else(|| "progressive".to_string()),
            key: key.to_string(),
        }),
        codec,
        duration_ms: None,
        bit_depth: None,
        sample_rate: None,
    })
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/media.rs"]
mod tests;
