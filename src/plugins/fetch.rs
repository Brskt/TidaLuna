/// Async handler for `plugin.fetch`: sends the request `plugins::outbound` admitted, with the
/// OAuth token injected server-side for TIDAL API hosts (the plugin never sees it), and returns the
/// reply, which [`PluginReply::into_json`] turns into a Response-like JSON.
use crate::plugins::outbound::{OutboundRequest, PluginFetchError};
use crate::util::byte_cap::OverCap;
use base64::Engine as _;

/// The most a reply's body may hold, decompressed: the largest text the app already takes from a
/// host a plugin names, a plugin's code or a store.
const MAX_REPLY_BODY: usize = 16 * 1024 * 1024;

/// The most a text body may take once escaped into the reply's JSON. Escaping more than doubles
/// only a body dense in control characters (six bytes each).
const MAX_REPLY_JSON: u64 = 2 * MAX_REPLY_BODY as u64;

/// Execute a plugin fetch request.
///
/// `token` - OAuth token to inject for Tidal API calls (empty = no injection).
pub(crate) async fn plugin_fetch(
    client: &crate::state::PluginClient,
    plugin_id: &str,
    request: OutboundRequest,
    token: &str,
) -> Result<PluginReply, PluginFetchError> {
    let url = request.url().as_str().to_string();
    let method = request.method();
    let is_tidal = is_tidal_api(&url);
    // The plugin never sees the token, and its own Authorization header wins.
    let inject = !token.is_empty() && is_tidal && !request.has_header("authorization");

    crate::vprintln!(
        "[PLUGIN:FETCH] {} {} {} ({})",
        plugin_id,
        method.as_str(),
        crate::util::redact_url_query(&url),
        if inject {
            "token injected"
        } else if !is_tidal {
            "no token"
        } else if request.has_header("authorization") {
            "its own authorization"
        } else {
            "no token held"
        }
    );

    let resp = client
        .send(request, inject.then_some(token))
        .await
        .map_err(PluginFetchError::of_send)?;

    let status = resp.status();
    let url = resp.url().to_string();
    let headers = header_lines(resp.headers());

    let body = resp
        .body(MAX_REPLY_BODY)
        .await
        .map_err(PluginFetchError::of_read)?;
    Ok(PluginReply {
        status,
        url,
        headers,
        body,
    })
}

/// A reply as received. The real tokens are scrubbed from it before [`PluginReply::into_json`]: a
/// body sent as base64 hides them from any later search.
pub(crate) struct PluginReply {
    pub(crate) status: reqwest::StatusCode,
    pub(crate) url: String,
    pub(crate) headers: Vec<(String, String)>,
    pub(crate) body: Vec<u8>,
}

impl PluginReply {
    /// `{ok, status, statusText, url, headers}` and the body, as `body` or `bodyBase64`.
    pub(crate) fn into_json(self) -> Result<String, PluginFetchError> {
        let body = ReplyBody::of(&self.body).map_err(PluginFetchError::TooLarge)?;
        serde_json::to_string(&Reply {
            status: self.status.as_u16(),
            status_text: self.status.canonical_reason().unwrap_or(""),
            ok: self.status.is_success(),
            url: &self.url,
            headers: &self.headers,
            body,
        })
        .map_err(|e| PluginFetchError::Body(e.to_string()))
    }
}

/// Every header line, a repeated name once per line: `new Headers(lines)` joins them as the page's
/// own `fetch` does. A value that is not visible ASCII is left out, as in `net.fetch`.
fn header_lines(headers: &reqwest::header::HeaderMap) -> Vec<(String, String)> {
    headers
        .iter()
        .filter_map(|(name, value)| Some((name.to_string(), value.to_str().ok()?.to_string())))
        .collect()
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Reply<'a> {
    status: u16,
    status_text: &'a str,
    ok: bool,
    url: &'a str,
    headers: &'a [(String, String)],
    #[serde(flatten)]
    body: ReplyBody<'a>,
}

/// UTF-8 goes as text, which the page encodes back to the same bytes. Decoding any other body to
/// text would lose bytes: it goes as base64.
#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
enum ReplyBody<'a> {
    Body(&'a str),
    BodyBase64(String),
}

impl<'a> ReplyBody<'a> {
    fn of(bytes: &'a [u8]) -> Result<Self, OverCap> {
        match std::str::from_utf8(bytes) {
            Ok(text) if escaped_len(text) > MAX_REPLY_JSON => Err(OverCap {
                max: MAX_REPLY_JSON,
            }),
            Ok(text) => Ok(Self::Body(text)),
            Err(_) => Ok(Self::BodyBase64(
                base64::engine::general_purpose::STANDARD.encode(bytes),
            )),
        }
    }
}

/// The length `text` takes as a JSON string, counted before any copy: a body over the cap is
/// refused without its escaped form ever being built.
fn escaped_len(text: &str) -> u64 {
    text.bytes()
        .map(|b| match b {
            b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 2,
            0x00..=0x1f => 6,
            _ => 1,
        })
        .sum()
}

/// Check if a URL points to Tidal's API (should receive the OAuth token).
/// HTTPS is part of the answer, not a separate concern: a true verdict attaches the real
/// access token, and this path runs from IPC straight into reqwest, never through Blink, so
/// no mixed-content check would upgrade or refuse a plaintext scheme on the way out.
pub(crate) fn is_tidal_api(url: &str) -> bool {
    let Ok(parsed) = url::Url::parse(url) else {
        return false;
    };
    parsed.scheme() == "https" && crate::ui::nav::is_tidal_api_host(parsed.host_str().unwrap_or(""))
}

#[cfg(test)]
#[path = "../../tests/unit/plugins/fetch.rs"]
mod tests;
