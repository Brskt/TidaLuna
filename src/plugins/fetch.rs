/// Async handler for `plugin.fetch`: sends the request `plugins::outbound` admitted, with the
/// OAuth token injected server-side for TIDAL API hosts (the plugin never sees it), and returns a
/// Response-like JSON.
use crate::plugins::outbound::{OutboundRequest, PluginFetchError};
use crate::util::byte_cap::OverCap;

/// The most a reply's body may hold, decompressed: the largest text the app already takes from a
/// host a plugin names, a plugin's code or a store.
const MAX_REPLY_BODY: usize = 16 * 1024 * 1024;

/// The most that body may take once escaped into the reply's JSON. Escaping more than doubles only
/// a body dense in control characters (six bytes each) or in invalid UTF-8 (three bytes each).
const MAX_REPLY_JSON: u64 = 2 * MAX_REPLY_BODY as u64;

/// Execute a plugin fetch request.
///
/// `token` - OAuth token to inject for Tidal API calls (empty = no injection).
/// Returns a JSON string with `{ok, status, statusText, url, headers, body}`.
pub(crate) async fn plugin_fetch(
    plugin_id: &str,
    request: OutboundRequest,
    token: &str,
) -> Result<String, PluginFetchError> {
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

    let resp = crate::state::plugin_client(&crate::state::PLUGIN_CLIENT)
        .await
        .map_err(PluginFetchError::of_send)?
        .send(request, inject.then_some(token))
        .await
        .map_err(PluginFetchError::of_send)?;

    let status = resp.status();
    let final_url = resp.url().to_string();
    let mut headers = serde_json::Map::new();
    for (k, v) in resp.headers() {
        if let Ok(v) = v.to_str() {
            headers.insert(
                k.as_str().to_string(),
                serde_json::Value::String(v.to_string()),
            );
        }
    }

    let body = resp
        .body(MAX_REPLY_BODY)
        .await
        .map_err(PluginFetchError::of_read)?;
    if escaped_len(&body) > MAX_REPLY_JSON {
        return Err(PluginFetchError::TooLarge(OverCap {
            max: MAX_REPLY_JSON,
        }));
    }
    // Lossy UTF-8, as `reqwest::Response::text` decodes without `charset`, minus the copy.
    let body = String::from_utf8(body)
        .unwrap_or_else(|e| String::from_utf8_lossy(e.as_bytes()).into_owned());

    serde_json::to_string(&Reply {
        status: status.as_u16(),
        status_text: status.canonical_reason().unwrap_or(""),
        ok: status.is_success(),
        url: &final_url,
        headers,
        body: &body,
    })
    .map_err(|e| PluginFetchError::Body(e.to_string()))
}

#[derive(serde::Serialize)]
#[serde(rename_all = "camelCase")]
struct Reply<'a> {
    status: u16,
    status_text: &'a str,
    ok: bool,
    url: &'a str,
    headers: serde_json::Map<String, serde_json::Value>,
    body: &'a str,
}

/// The length `body` takes as a JSON string, decoded as `String::from_utf8_lossy` decodes it.
/// Counted before any copy (the body never grows in memory past what it is judged by); an invalid
/// sequence becomes U+FFFD, three bytes JSON leaves unescaped.
fn escaped_len(body: &[u8]) -> u64 {
    body.utf8_chunks()
        .map(|chunk| {
            let valid: u64 = chunk
                .valid()
                .bytes()
                .map(|b| match b {
                    b'"' | b'\\' | b'\x08' | b'\t' | b'\n' | b'\x0c' | b'\r' => 2,
                    0x00..=0x1f => 6,
                    _ => 1,
                })
                .sum();
            valid + if chunk.invalid().is_empty() { 0 } else { 3 }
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
