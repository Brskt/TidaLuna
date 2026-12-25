//! net.fetch RPC: the Bun child emits a net.fetch line on stdout; we HTTP it via
//! reqwest and write net.fetch.result back. `read_replies` drops the line of a process that
//! was not granted the network. Each plugin's process holds its own client pair (follow +
//! no-redirect) over one jar; cookies can't link plugins. In-flight fetches are tracked by
//! reqId for net.fetch.cancel to drop one.

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine;
use serde_json::Value;
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use super::host::Host;
use crate::plugins::outbound::{MAX_BODY_BYTES, OutboundRequest, PluginFetchError};

/// Per-request timeout.
const REQUEST_TIMEOUT_SECS: u64 = 30;
/// Cap on concurrent in-flight egress fetches (each may buffer up to the body cap).
const MAX_CONCURRENT_FETCHES: usize = 16;

/// How a `net.fetch` follows HTTP redirects (mirrors the WHATWG `redirect` init).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) enum RedirectMode {
    Follow,
    Manual,
    Error,
}

/// A validated `net.fetch` request.
pub(crate) struct ParsedFetch {
    pub req_id: Value,
    pub request: OutboundRequest,
    pub redirect: RedirectMode,
}

/// Read the `redirect` init (defaults to follow, matching `fetch`).
fn parse_redirect_mode(req: &Value) -> RedirectMode {
    match req.get("redirect").and_then(|v| v.as_str()) {
        Some("manual") => RedirectMode::Manual,
        Some("error") => RedirectMode::Error,
        _ => RedirectMode::Follow,
    }
}

/// Admit a `net.fetch` request. On refusal, returns the request id (so the caller can
/// still send a `net.fetch.result` error) plus a one-line message. `data:`/`blob:` are resolved in
/// the child; the admission refuses any other scheme but http(s), on what the URL parses to.
/// The body cap runs here, before the concurrency semaphore in `run_fetch`.
pub(crate) fn parse_fetch_request(req: &Value) -> Result<ParsedFetch, (Value, String)> {
    let req_id = req.get("reqId").cloned().unwrap_or(Value::Null);
    let request = OutboundRequest::from_pairs(req)
        .map_err(|refusal| (req_id.clone(), refusal.to_string()))?;
    Ok(ParsedFetch {
        req_id,
        request,
        redirect: parse_redirect_mode(req),
    })
}

/// Serialize a successful `net.fetch.result`. Headers are an ordered array of
/// `[name, value]` pairs (preserving duplicate Set-Cookie/Link), plus the final
/// URL and whether a redirect was followed. Body is base64-encoded.
pub(crate) fn build_ok_result(
    req_id: &Value,
    status: u16,
    status_text: &str,
    headers: &[(String, String)],
    final_url: &str,
    redirected: bool,
    body: &[u8],
) -> String {
    let harr: Vec<Value> = headers
        .iter()
        .map(|(k, v)| Value::Array(vec![Value::String(k.clone()), Value::String(v.clone())]))
        .collect();
    let body_b64 = base64::engine::general_purpose::STANDARD.encode(body);
    serde_json::json!({
        "type": "net.fetch.result",
        "reqId": req_id,
        "ok": true,
        "status": status,
        "statusText": status_text,
        "url": final_url,
        "redirected": redirected,
        "headers": Value::Array(harr),
        "body": body_b64,
    })
    .to_string()
}

/// Serialize a failed `net.fetch.result`.
pub(crate) fn build_error_result(req_id: &Value, msg: &str) -> String {
    serde_json::json!({
        "type": "net.fetch.result",
        "reqId": req_id,
        "ok": false,
        "error": msg,
    })
    .to_string()
}

/// One process's two clients over one jar: one follows redirects, one does not (for
/// `redirect:'manual'`/`'error'`). The jar's cookies persist across redirect modes and end with the
/// process; a reinstalled plugin's new process starts with none.
pub(super) struct Clients {
    follow: reqwest::Client,
    manual: reqwest::Client,
}

impl Clients {
    pub(super) fn new() -> Self {
        let jar = Arc::new(reqwest::cookie::Jar::default());
        Self {
            follow: crate::state::build_native_client(jar.clone(), crate::state::Hops::Follow),
            manual: crate::state::build_native_client(jar, crate::state::Hops::Never),
        }
    }

    pub(super) fn for_mode(&self, redirect: RedirectMode) -> reqwest::Client {
        match redirect {
            RedirectMode::Follow => self.follow.clone(),
            RedirectMode::Manual | RedirectMode::Error => self.manual.clone(),
        }
    }
}

/// Bound concurrent egress: a plugin firing many fetches would otherwise spawn
/// unbounded 25 MB buffers at once.
static FETCH_SEMAPHORE: LazyLock<Semaphore> =
    LazyLock::new(|| Semaphore::new(MAX_CONCURRENT_FETCHES));

/// Map a request's `reqId` to a stable cancellation key (None if absent/null).
fn reqid_key(req: &Value) -> Option<String> {
    match req.get("reqId") {
        None | Some(Value::Null) => None,
        Some(v) => Some(v.to_string()),
    }
}

/// Spawn a `net.fetch` on the runtime, tracked against a later `net.fetch.cancel`. It ends with the
/// process, and one asked for after that never runs: its result would have no reader.
pub(super) fn dispatch(req: Value, host: Arc<Host>) {
    let key = reqid_key(&req);
    let token = host.ended().child_token();
    if let Some(ref k) = key {
        host.live().insert_fetch(k.clone(), token.clone());
    }
    tokio::spawn(handle_net_fetch(req, host, token, key));
}

/// Cancel an in-flight `net.fetch` (the child aborted via AbortSignal).
pub(super) fn cancel(req: &Value, host: &Host) {
    if let Some(k) = reqid_key(req) {
        host.live().cancel_fetch(&k);
    }
}

/// Run one `net.fetch`, sending its result to `host`, unless cancelled first.
async fn handle_net_fetch(
    req: Value,
    host: Arc<Host>,
    token: CancellationToken,
    key: Option<String>,
) {
    tokio::select! {
        biased;
        // The child already rejected the plugin's promise, or is gone; drop silently.
        _ = token.cancelled() => {}
        _ = run_fetch(req, &host) => {}
    }
    if let Some(k) = key {
        host.live().forget_fetch(&k);
    }
}

/// Execute the HTTP round-trip and send a result. Errors become `ok:false`
/// results, never panics.
async fn run_fetch(req: Value, host: &Host) {
    // Named by the process that asked, never by a field of its request.
    let plugin = host.owner().as_str();
    let parsed = match parse_fetch_request(&req) {
        Ok(p) => p,
        Err((req_id, msg)) => {
            crate::vprintln!(
                "[NATIVE:FETCH] {} REFUSED to {}: {msg}",
                plugin,
                crate::util::refused_host(req.get("url").and_then(|v| v.as_str()).unwrap_or(""))
            );
            host.send_raw(build_error_result(&req_id, &msg));
            return;
        }
    };

    let Ok(_permit) = FETCH_SEMAPHORE.acquire().await else {
        return;
    };

    let url = parsed.request.url().as_str().to_string();
    let method = parsed.request.method().as_str();
    let client = host.client(parsed.redirect);
    let builder = parsed
        .request
        .build(&client)
        .timeout(Duration::from_secs(REQUEST_TIMEOUT_SECS));

    let resp = match builder.send().await {
        Ok(r) => r,
        Err(e) => {
            // The error's text loses the request URL, which would bypass the redaction below.
            let e = PluginFetchError::of_send(e);
            crate::vprintln!(
                "[NATIVE:FETCH] {} {} {} ERR {}",
                plugin,
                method,
                crate::util::redact_url_query(&url),
                e
            );
            host.send_raw(build_error_result(&parsed.req_id, &e.to_string()));
            return;
        }
    };

    let status = resp.status().as_u16();
    // redirect:'error' must reject any 3xx (the manual client doesn't follow).
    if parsed.redirect == RedirectMode::Error && (300..400).contains(&status) {
        host.send_raw(build_error_result(&parsed.req_id, "redirect not allowed"));
        return;
    }
    let status_text = resp.status().canonical_reason().unwrap_or("").to_string();
    let final_url = resp.url().to_string();
    let redirected = final_url != url;

    let mut headers: Vec<(String, String)> = Vec::new();
    for (name, value) in resp.headers() {
        if let Ok(s) = value.to_str() {
            headers.push((name.as_str().to_string(), s.to_string()));
        }
    }

    // A hard cap, fail-closed on oversize.
    let mut body = match crate::state::read_capped(resp, MAX_BODY_BYTES).await {
        Ok(body) => body,
        Err(crate::state::ReadFault::Over(_)) => {
            host.send_raw(build_error_result(
                &parsed.req_id,
                "response body exceeds limit",
            ));
            return;
        }
        Err(fault) => {
            let e = PluginFetchError::of_read(fault);
            crate::vprintln!(
                "[NATIVE:FETCH] {} {} {} ERR {}",
                plugin,
                method,
                crate::util::redact_url_query(&url),
                e
            );
            host.send_raw(build_error_result(&parsed.req_id, &e.to_string()));
            return;
        }
    };

    // Defence-in-depth: scrub a leaked real token from a text body before the
    // plugin sees it. A binary body (cover art) can't hold a UTF-8 token.
    let scrubbed = std::str::from_utf8(&body)
        .ok()
        .map(|t| crate::ipc::plugin::scrub_real_tokens(t.to_string()));
    if let Some(s) = scrubbed
        && s.as_bytes() != body.as_slice()
    {
        body = s.into_bytes();
    }

    crate::vprintln!(
        "[NATIVE:FETCH] {} {} {} {} ({} bytes)",
        plugin,
        method,
        crate::util::redact_url_query(&url),
        status,
        body.len()
    );

    host.send_raw(build_ok_result(
        &parsed.req_id,
        status,
        &status_text,
        &headers,
        &final_url,
        redirected,
        &body,
    ));
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/net_fetch.rs"]
mod tests;
