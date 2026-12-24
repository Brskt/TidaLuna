//! Pure media resolution helpers.
//!
//! Functions in this module do not access `QueueManager` state. They either
//! name the track a `QueueItem` stands for (fully deterministic) or
//! resolve a `media_id` to a streaming URL by calling the TIDAL
//! `playbackinfo` endpoint (HTTP, but stateless aside from the `reqwest`
//! client and the content-server config passed in as arguments, and this
//! PC's session when the phone's token gets a locked manifest).
//!
//! Keeping these responsibilities outside the façade means the queue state
//! machine never needs to reason about DASH/BTS manifest parsing, and the
//! resolution logic is trivially unit-testable against synthesised inputs.

use std::num::NonZeroU32;

use base64::Engine as _;

use crate::connect::consts;
use crate::connect::receiver::cast::DeviceKey;
use crate::connect::types::{
    LoadSource, MediaInfo, MediaMetadata, NamedMedia, QueueItem, ResolvedStream, ServerInfo,
};

use super::http::{ConnectHttp, ConnectRoot, resolve_auth_header, send_error};
use super::{QueueError, own_session};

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
        .and_then(|di| di.duration_ms)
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
        /// The casting device, known only here: TIDAL has accepted the token that names it.
        device: Option<DeviceKey>,
    },
    /// `playbackinfo` answered 401: the track waits for the controller's next token. `body` is
    /// TIDAL's answer, for the controller to read the expiry from.
    TokenExpired { media: MediaInfo, body: String },
    /// Anything else. Never a fallback onto a url the peer named: there is none to fall back on.
    /// `by_server` is TIDAL's own refusal, which the controller hears; the receiver's own has none.
    Refused {
        media: MediaInfo,
        by_server: Option<ServerRefusal>,
    },
}

/// The status TIDAL refused a track with, and its body, which goes to the controller alone.
pub(super) struct ServerRefusal {
    pub(super) status: u16,
    pub(super) body: String,
}

enum Unresolvable {
    TokenExpired(String),
    Refused(Option<ServerRefusal>),
}

impl Unresolvable {
    /// The refusal of a request made with this PC's session. A 401 there is not the phone's to
    /// renew: told of it, the phone would send a new token of its own and get the same answer.
    fn of_own_session(self) -> Self {
        match self {
            Self::TokenExpired(_) => {
                crate::verr!(
                    "[connect::queue] TIDAL refused this PC's session (401), track will not load"
                );
                Self::Refused(None)
            }
            refused => refused,
        }
    }
}

/// Why a manifest gives no stream.
#[derive(Debug)]
enum Unreadable {
    /// Under DRM, or of a kind only TIDAL's own apps read. TIDAL picks it by the token's client:
    /// another token may get one the receiver reads.
    Locked(String),
    /// Already logged.
    Broken,
}

/// A manifest TIDAL answered with, its mime, and the format it named the stream by.
struct Answer {
    mime: String,
    manifest: Vec<u8>,
    stream: ResolvedStream,
}

impl Answer {
    fn parse(&self) -> Result<ParsedManifest, Unreadable> {
        match self.mime.as_str() {
            "application/dash+xml" => parse_dash_manifest(&self.manifest),
            "application/vnd.tidal.bts" => parse_bts_manifest(&self.manifest),
            // The manifest's urls are signed credentials: only its kind is named.
            mime => Err(Unreadable::Locked(format!(
                "manifest {mime} is not one the receiver reads ({})",
                content_kind(&self.manifest)
            ))),
        }
    }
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
        Ok(source) => Resolution::Resolved {
            media,
            source,
            device: content_server
                .and_then(|cs| own_session::device_of(&cs.server_url, &resolve_auth_header(cs))),
        },
        Err(Unresolvable::Refused(by_server)) => Resolution::Refused { media, by_server },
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
    let Some(cs) = content_server else {
        crate::verr!(
            "[connect::queue] No content server for media resolution, track will not load"
        );
        return Err(Unresolvable::Refused(None));
    };
    let phone = resolve_auth_header(cs);
    let quality = cs
        .query_parameters
        .get("audioquality")
        .and_then(|v| v.as_str())
        .unwrap_or("HI_RES_LOSSLESS");

    let id = media.media_id.clone();
    let mut answer = fetch_playbackinfo(http, &cs.server_url, &phone, quality, &id).await?;
    let mut parsed = answer.parse();
    if let Err(Unreadable::Locked(why)) = &parsed {
        crate::vprintln!(
            "[connect::queue] playbackinfo {id}: {why}, asking with this PC's session"
        );
        let phone = phone.strip_prefix("Bearer ").unwrap_or(&phone);
        let token = own_session::token_for(&cs.server_url, phone)
            .await
            .map_err(|refusal| {
                crate::verr!(
                    "[connect::queue] playbackinfo {id}: {why}, and {refusal}, track will not load"
                );
                Unresolvable::Refused(None)
            })?;
        let server = own_session::server();
        answer = fetch_playbackinfo(http, &server, &format!("Bearer {token}"), quality, &id)
            .await
            .map_err(Unresolvable::of_own_session)?;
        parsed = answer.parse();
    }
    let parsed = parsed.map_err(|unreadable| {
        // Ungated like a parse failure: the track never starts.
        if let Unreadable::Locked(why) = unreadable {
            crate::verr!(
                "[connect::queue] playbackinfo {id}: {why} for this PC's session too, track will \
                 not load"
            );
        }
        Unresolvable::Refused(None)
    })?;
    media.stream_type = parsed.codec;
    if let Some(duration_ms) = parsed.duration_ms
        && let Some(metadata) = media.metadata.as_mut()
        && metadata.duration.is_none()
    {
        metadata.duration = Some(duration_ms);
    }
    media.stream = Some(
        answer
            .stream
            .stated_by_manifest(parsed.bit_depth, parsed.sample_rate),
    );
    Ok(parsed.source)
}

/// `playbackinfo`, as TIDAL's player asks it: the manifest TIDAL picks for the token's client.
async fn fetch_playbackinfo(
    http: &ConnectHttp,
    server_url: &str,
    auth_header: &str,
    quality: &str,
    id: &str,
) -> Result<Answer, Unresolvable> {
    let query = [
        ("audioquality", quality),
        ("playbackmode", "STREAM"),
        ("assetpresentation", "FULL"),
    ];
    let target = match ConnectRoot::admit_logged(server_url)
        .and_then(|root| root.url(&["tracks", id, "playbackinfo"], &query))
    {
        Ok(target) => target,
        // Neither the URL nor the id is logged; a refused segment is named by its index.
        Err(e) => {
            crate::verr!("[connect::queue] playbackinfo refused: {e}");
            return Err(Unresolvable::Refused(None));
        }
    };
    crate::vprintln!("[connect::queue] Resolving media {id} via {}", target.url);
    let request = http.get(&target).header("Authorization", auth_header);
    let body = read_answer(request, id).await?;

    let text_of = |key: &str| body.get(key).and_then(|v| v.as_str()).unwrap_or("none");
    let mime = text_of("manifestMimeType");
    crate::vprintln2!(
        "[connect::queue] playbackinfo {id}: manifest {mime}, quality {}, mode {}",
        text_of("audioQuality"),
        text_of("audioMode")
    );
    let Some(manifest_b64) = body.get("manifest").and_then(|v| v.as_str()) else {
        crate::verr!("[connect::queue] playbackinfo {id}: no manifest, track will not load");
        return Err(Unresolvable::Refused(None));
    };
    let manifest = match base64::engine::general_purpose::STANDARD.decode(manifest_b64) {
        Ok(bytes) => bytes,
        Err(e) => {
            crate::verr!(
                "[connect::queue] playbackinfo {id}: manifest is not base64 ({e}), track will not load"
            );
            return Err(Unresolvable::Refused(None));
        }
    };
    Ok(Answer {
        mime: mime.to_string(),
        manifest,
        stream: ResolvedStream::from_playbackinfo(&body),
    })
}

/// Sends a `playbackinfo` request and reads TIDAL's JSON answer. A 401 keeps its body for the
/// controller, which renews the token; any other status is a refusal the controller hears too.
async fn read_answer(
    request: reqwest::RequestBuilder,
    id: &str,
) -> Result<serde_json::Value, Unresolvable> {
    let response = match request
        .timeout(std::time::Duration::from_secs(consts::HTTP_TIMEOUT_SECS))
        .send()
        .await
        .map_err(send_error)
    {
        Ok(response) => response,
        Err(QueueError::RedirectRefused) => {
            crate::verr!(
                "[connect::queue] playbackinfo {id} refused: redirect left the service hosts"
            );
            return Err(Unresolvable::Refused(None));
        }
        Err(e) => {
            crate::verr!(
                "[connect::queue] playbackinfo {id} request failed, track will not load: {e}"
            );
            return Err(Unresolvable::Refused(None));
        }
    };
    let status = response.status();
    match StatusVerdict::of(status) {
        StatusVerdict::Answered => {}
        StatusVerdict::TokenExpired => {
            crate::vprintln!("[connect::queue] playbackinfo {id}: 401");
            // The body goes to the controller alone, never to the log.
            return Err(Unresolvable::TokenExpired(
                response.text().await.unwrap_or_default(),
            ));
        }
        StatusVerdict::Refused => {
            crate::verr!("[connect::queue] playbackinfo {id}: HTTP {status}, track will not load");
            return Err(Unresolvable::Refused(Some(ServerRefusal {
                status: status.as_u16(),
                body: response.text().await.unwrap_or_default(),
            })));
        }
    }
    response.json().await.map_err(|e| {
        // The URL stays out of the log; the cause, printed by `{:#}`, says what failed.
        let e = anyhow::Error::new(e.without_url());
        crate::verr!(
            "[connect::queue] playbackinfo {id}: answer is not JSON ({e:#}), track will not load"
        );
        Unresolvable::Refused(None)
    })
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
fn parse_dash_manifest(manifest_bytes: &[u8]) -> Result<ParsedManifest, Unreadable> {
    let manifest_str = String::from_utf8_lossy(manifest_bytes).to_string();
    crate::vprintln!(
        "[connect::queue] DASH manifest ({} bytes)",
        manifest_str.len()
    );
    // Its segments are encrypted: they would download, then never decode.
    if manifest_str.contains("ContentProtection") {
        return Err(Unreadable::Locked("DASH manifest is under DRM".to_string()));
    }
    match crate::player::dash::parse_dash_mpd(&manifest_str) {
        Ok(dash) => {
            crate::vprintln!(
                "[connect::queue] DASH resolved: {} segments",
                dash.segment_urls.len()
            );
            let format = base_codec(&dash.codec);
            Ok(ParsedManifest {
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
            Err(Unreadable::Broken)
        }
    }
}

/// A BTS JSON manifest (FLAC/lossless): its first url, the codec and the key, empty for a clear
/// stream.
fn parse_bts_manifest(manifest_bytes: &[u8]) -> Result<ParsedManifest, Unreadable> {
    let manifest: serde_json::Value = match serde_json::from_slice(manifest_bytes) {
        Ok(v) => v,
        Err(e) => {
            crate::verr!(
                "[connect::queue] BTS manifest parse failed ({}), track will not load: {e}",
                content_kind(manifest_bytes)
            );
            return Err(Unreadable::Broken);
        }
    };

    let Some(url) = manifest
        .get("urls")
        .and_then(|v| v.as_array())
        .and_then(|urls| urls.first())
        .and_then(|v| v.as_str())
    else {
        crate::verr!("[connect::queue] BTS manifest names no url, track will not load");
        return Err(Unreadable::Broken);
    };
    crate::vprintln!(
        "[connect::queue] Resolved: {}",
        crate::util::redact_url_query(url)
    );
    let codec = manifest
        .get("codecs")
        .and_then(|v| v.as_str())
        .map(base_codec);
    let text_of = |field: &str| manifest.get(field).and_then(|v| v.as_str()).unwrap_or("");
    // A clear stream's `keyId`, if it names one, is not to be applied: it would garble the audio.
    let key = match (text_of("encryptionType"), text_of("keyId")) {
        ("OLD_AES", key) => key,
        ("NONE", _) | ("", "") => "",
        (other, _) => {
            return Err(Unreadable::Locked(format!(
                "BTS manifest is locked (encryption {other:?})"
            )));
        }
    };
    Ok(ParsedManifest {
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

/// What a manifest's bytes look like (first non-blank byte, length), never its content.
fn content_kind(bytes: &[u8]) -> String {
    let kind = match bytes.iter().find(|b| !b.is_ascii_whitespace()) {
        Some(b'<') => "XML",
        Some(b'{' | b'[') => "JSON",
        Some(_) => "neither XML nor JSON",
        None => "empty",
    };
    format!("{kind}, {} bytes", bytes.len())
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/media.rs"]
mod tests;
