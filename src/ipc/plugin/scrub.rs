use crate::app_state::{AppState, with_state};
use crate::plugins::fetch::PluginReply;

/// Real OAuth tokens in play paired with the opaque they map to. Single source for the scrubs
/// (both halves) and for `leaks_real_token` (the real one).
fn real_token_pairs(state: &AppState) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = Vec::new();
    if let Some(ref ts) = state.token_state {
        pairs.push((
            ts.current.access_token.clone(),
            ts.current.opaque_at.clone(),
        ));
        pairs.push((
            ts.current.refresh_token.clone(),
            ts.current.opaque_rt.clone(),
        ));
        if let Some(ref prev) = ts.previous {
            pairs.push((prev.access_token.clone(), prev.opaque_at.clone()));
            pairs.push((prev.refresh_token.clone(), prev.opaque_rt.clone()));
        }
    }
    pairs
}

/// The token pairs, cloned under the state lock, which is released before any scan: a
/// plugin-sized payload must not hold every other `with_state` caller.
fn real_token_snapshot() -> Vec<(String, String)> {
    with_state(|state| real_token_pairs(state)).unwrap_or_default()
}

/// True if `url`/`payload` contains any real OAuth token, however the plugin got it.
pub(super) fn leaks_real_token(url: &str, payload: Option<&str>) -> bool {
    leaks_real_token_with(url, payload, &real_token_snapshot())
}

/// Unlike the scrub, no length floor: a short real token is still a leak to refuse.
fn leaks_real_token_with(url: &str, payload: Option<&str>, pairs: &[(String, String)]) -> bool {
    pairs.iter().any(|(real, _)| {
        !real.is_empty()
            && (url.contains(real.as_str()) || payload.is_some_and(|p| p.contains(real.as_str())))
    })
}

/// Replace any real OAuth token present in `text` with its opaque counterpart.
/// `pairs` is (real_token, replacement), gathered from the token state.
fn scrub_real_tokens_with(text: String, pairs: &[(String, String)]) -> String {
    let mut out = text;
    for (real, replacement) in pairs {
        // Skip values under 8 bytes: a substring match would corrupt a body that merely
        // contains a few common characters.
        if real.len() < 8 {
            continue;
        }
        if out.contains(real.as_str()) {
            crate::vprintln!("[PLUGIN:FETCH] scrubbed a real token from a plugin-facing response");
            out = out.replace(real.as_str(), replacement);
        }
    }
    out
}

/// `scrub_real_tokens_with` on raw bytes. A token is ASCII, which never lies inside an invalid
/// sequence: each valid run holds it whole, and swapping ASCII for ASCII keeps a body's validity.
fn scrub_body_with(body: Vec<u8>, pairs: &[(String, String)]) -> Vec<u8> {
    match String::from_utf8(body) {
        Ok(text) => scrub_real_tokens_with(text, pairs).into_bytes(),
        Err(invalid) => {
            let bytes = invalid.into_bytes();
            let mut out = Vec::with_capacity(bytes.len());
            for chunk in bytes.utf8_chunks() {
                let valid = scrub_real_tokens_with(chunk.valid().to_owned(), pairs);
                out.extend_from_slice(valid.as_bytes());
                out.extend_from_slice(chunk.invalid());
            }
            out
        }
    }
}

/// `scrub_real_tokens` on every part of a reply, before its body is encoded for the plugin.
pub(super) fn scrub_reply(reply: &mut PluginReply) {
    scrub_reply_with(reply, &real_token_snapshot());
}

fn scrub_reply_with(reply: &mut PluginReply, pairs: &[(String, String)]) {
    reply.url = scrub_real_tokens_with(std::mem::take(&mut reply.url), pairs);
    for (name, value) in &mut reply.headers {
        *name = scrub_real_tokens_with(std::mem::take(name), pairs);
        *value = scrub_real_tokens_with(std::mem::take(value), pairs);
    }
    reply.body = scrub_body_with(std::mem::take(&mut reply.body), pairs);
}

/// Replace any real OAuth token in a plugin-facing response with its opaque nonce. TIDAL APIs
/// don't echo the bearer: this is normally a no-op.
pub(crate) fn scrub_real_tokens(text: String) -> String {
    scrub_real_tokens_with(text, &real_token_snapshot())
}

#[cfg(test)]
#[path = "../../../tests/unit/ipc/plugin/scrub.rs"]
mod tests;
