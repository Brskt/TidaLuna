use crate::audio::flac_tags::Picture;
use crate::state::is_media_host;
use crate::ui::hosts::{HostShape, Name};
use crate::util::Refused;
use futures_util::StreamExt;
use std::time::Duration;

/// Bounds the bytes a whole download receives (all `MAX_URLS` urls share it), not one response: a
/// response that never ends would otherwise fill the disk for as long as the deadline lasts. The
/// player's own load cap: a track the player would refuse to load is no track to download.
const MAX_DOWNLOAD_BYTES: u64 = crate::audio::download::LOAD_BYTE_BUDGET;
/// Cover art is an image, not an album.
const MAX_COVER_BYTES: usize = 16 * 1024 * 1024;

/// Bounds a hang, not throughput: a peer that connects and then sends nothing would leave
/// the renderer's promise pending for the life of the process.
const TRACK_TIMEOUT: Duration = Duration::from_secs(30 * 60);
/// Bounds the whole run, not one url. A 4096-url list each inside its own `TRACK_TIMEOUT` would
/// otherwise hold the single download permit for months.
const WHOLE_DOWNLOAD_TIMEOUT: Duration = Duration::from_secs(60 * 60);
const COVER_TIMEOUT: Duration = Duration::from_secs(30);

/// Cover art comes from its own host and does not belong on the media list.
fn is_tidal_artwork_host(name: Name<'_>) -> bool {
    name.is("resources.tidal.com")
}

/// HTTPS on a host `allow` names. A host with an empty label or a final dot is no [`Name`] and
/// never passes, and the parsed host is the one judged: `https://lgf.audio.tidal.com@evil.com/` is
/// `evil.com`.
fn allowed_parsed(url: &url::Url, allow: fn(Name<'_>) -> bool) -> bool {
    url.scheme() == "https" && matches!(HostShape::of(url), HostShape::Name(name) if allow(name))
}

/// General outbound http is the trust-gated native `http(s)` module. This must not become a
/// second, unprompted way to the same thing.
fn allowed_url(url: &str, allow: fn(Name<'_>) -> bool) -> bool {
    url::Url::parse(url).is_ok_and(|parsed| allowed_parsed(&parsed, allow))
}

/// The same rule at every redirect hop. Checking the submitted url alone would be bypassed by an
/// open redirect on an allowed host, and the shared client follows redirects with no policy at all.
/// Media and artwork share one client; either host is acceptable mid-chain.
fn redirect_allowed(url: &url::Url) -> bool {
    allowed_parsed(url, is_media_host) || allowed_parsed(url, is_tidal_artwork_host)
}

/// Downloads use their own client, its redirect policy narrower than the plugin class.
static DOWNLOAD_CLIENT: std::sync::LazyLock<reqwest::Client> = std::sync::LazyLock::new(|| {
    crate::state::build_host_checked_client(
        redirect_allowed,
        "redirect left the allowed TIDAL hosts",
    )
});

/// What is left of the run's deadline, capped at the per-request limit; `None` once it has passed.
/// Derived from the deadline rather than tracked beside it: reqwest's timeout covers the streamed
/// body; clamping it is what bounds the run. A request admitted just before the deadline with its
/// own full `TRACK_TIMEOUT` would otherwise hold the single download permit half again as long.
fn next_request_timeout(remaining: Duration) -> Option<Duration> {
    (!remaining.is_zero()).then(|| TRACK_TIMEOUT.min(remaining))
}

/// The receiving end of a download went away: its error, not this one, is the download's.
#[derive(Debug)]
pub(super) struct SinkGone;

impl std::fmt::Display for SinkGone {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("the download's writer stopped")
    }
}

impl std::error::Error for SinkGone {}

/// Stream every url's body into `sink`, chunk by chunk, and stop at the ceiling. `Content-Length`
/// is absent on a chunked response; the bytes are counted as they come.
pub(super) async fn fetch_track(
    urls: &[String],
    sink: &tokio::sync::mpsc::Sender<Vec<u8>>,
) -> anyhow::Result<()> {
    // `TRACK_TIMEOUT` bounds one url. With a list that long, a peer trickling a byte inside each
    // url's own window would hold the single download permit for months and block every other
    // plugin. The whole run gets a deadline too.
    let deadline = tokio::time::Instant::now() + WHOLE_DOWNLOAD_TIMEOUT;
    let mut received = 0u64;
    for url in urls {
        if !allowed_url(url, is_media_host) {
            // Gated, like the ingress refusal in `super::mod`: the caller learns of it from its own
            // 403 (the log is not the only channel), and an ungated write would let a refused-call
            // loop drive the disk from the renderer.
            crate::vprintln!(
                "[DOWNLOAD] Refused a url outside the TIDAL media hosts: {}",
                crate::util::refused_host(url)
            );
            return Err(Refused("download url is not a TIDAL media url").into());
        }
        let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
        let Some(timeout) = next_request_timeout(remaining) else {
            anyhow::bail!("download exceeded {WHOLE_DOWNLOAD_TIMEOUT:?}");
        };
        let resp = DOWNLOAD_CLIENT.get(url).timeout(timeout).send().await?;
        if !resp.status().is_success() {
            anyhow::bail!("upstream status {}", resp.status());
        }
        let mut stream = resp.bytes_stream();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk?;
            received =
                crate::util::byte_cap::bump_capped(received, chunk.len(), MAX_DOWNLOAD_BYTES)
                    .map_err(|over| anyhow::anyhow!("download {over}"))?;
            sink.send(chunk.to_vec()).await.map_err(|_| SinkGone)?;
        }
    }
    Ok(())
}

pub(super) async fn fetch_cover(url: &str) -> Option<Picture> {
    if !allowed_url(url, is_tidal_artwork_host) {
        crate::vprintln!("[DOWNLOAD] Cover url is not a TIDAL artwork url, skipping it");
        return None;
    }
    let resp = match DOWNLOAD_CLIENT.get(url).timeout(COVER_TIMEOUT).send().await {
        Ok(resp) => resp,
        Err(e) => {
            crate::vprintln!("[DOWNLOAD] Cover fetch failed: {:#}", anyhow::Error::new(e));
            return None;
        }
    };
    if !resp.status().is_success() {
        crate::vprintln!("[DOWNLOAD] Cover fetch returned {}", resp.status());
        return None;
    }

    // The spec requires printable ASCII here; a parameterised or non-ASCII header
    // value is rejected rather than written into the block.
    let mime = resp
        .headers()
        .get(reqwest::header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(|value| value.split(';').next().unwrap_or(value).trim().to_string())
        .filter(|mime| mime.starts_with("image/") && mime.is_ascii())
        .unwrap_or_else(|| "image/jpeg".to_string());

    let mut data = Vec::new();
    let mut stream = resp.bytes_stream();
    while let Some(chunk) = stream.next().await {
        let chunk = match chunk {
            Ok(chunk) => chunk,
            Err(e) => {
                let e = anyhow::Error::new(e);
                crate::vprintln!("[DOWNLOAD] Cover body read failed: {e:#}");
                return None;
            }
        };
        if data.len() + chunk.len() > MAX_COVER_BYTES {
            crate::vprintln!("[DOWNLOAD] Cover art is over the size ceiling, skipping it");
            return None;
        }
        data.extend_from_slice(&chunk);
    }
    Some(Picture { mime, data })
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/download/net.rs"]
mod tests;
