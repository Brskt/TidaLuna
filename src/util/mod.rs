use std::borrow::Cow;

pub(crate) mod bounded_lines;
pub(crate) mod byte_cap;
pub(crate) mod closable;
pub(crate) mod device_name;
pub(crate) mod fmt;
pub(crate) mod json;
pub(crate) mod latest_slot;
pub(crate) mod metadata;
pub(crate) mod mp4_samples;
pub(crate) mod one_at_a_time;
pub(crate) mod path_reach;
pub(crate) mod reply;
pub(crate) mod slot_pool;
pub(crate) mod staged_file;

/// Truncate `s` to at most `max_bytes`, snapping the end down to a UTF-8 char
/// boundary; it never panics on multi-byte characters.
pub(crate) fn truncate_str(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut end = max_bytes;
    while !s.is_char_boundary(end) {
        end -= 1;
    }
    &s[..end]
}

/// Replace a URL's query string and/or fragment with a redaction marker so
/// secrets carried there (OAuth `code`/`state`, tokens in a fragment) never reach
/// logs. The scheme/host/path are kept for debugging.
pub(crate) fn redact_url_query(url: &str) -> Cow<'_, str> {
    match url.find(['?', '#']) {
        Some(idx) => Cow::Owned(format!("{}?<redacted>", &url[..idx])),
        // No query/fragment: borrow the input, no allocation (the common case).
        None => Cow::Borrowed(url),
    }
}

const SIGNED_PARAMS: [&str; 3] = ["Policy=", "Signature=", "Key-Pair-Id="];

/// `text` with the value of each CloudFront signature parameter replaced: a segment URL a
/// page logs keeps its path but not its credential. Borrows the input when nothing matches.
pub(crate) fn redact_signed_params(text: &str) -> Cow<'_, str> {
    let is_value_end = |c: char| c.is_whitespace() || matches!(c, '&' | '"' | '\'');
    let mut out: Option<String> = None;
    let mut done = 0;
    let mut scan = 0;
    while scan < text.len() {
        let hit = text[scan..].char_indices().find_map(|(i, c)| {
            if !matches!(c, '?' | '&') {
                return None;
            }
            let name_at = scan + i + 1;
            SIGNED_PARAMS
                .iter()
                .find(|name| text[name_at..].starts_with(**name))
                .map(|name| name_at + name.len())
        });
        let Some(value_start) = hit else { break };
        let value_len = text[value_start..]
            .find(is_value_end)
            .unwrap_or(text.len() - value_start);
        let out = out.get_or_insert_with(|| String::with_capacity(text.len()));
        out.push_str(&text[done..value_start]);
        out.push_str("<redacted>");
        done = value_start + value_len;
        scan = done;
    }
    match out {
        Some(mut out) => {
            out.push_str(&text[done..]);
            Cow::Owned(out)
        }
        None => Cow::Borrowed(text),
    }
}

/// `text` with the secrets of every URL cut, as a panic's `Debug` of a `reqwest::Error` or a
/// `url::Url` prints them. A run ends at whitespace, at `"`, `<` and `>` (which `url` encodes) or
/// at a backtick or backslash; `Url`'s fields carry no `://` and are cut by name. Takes no lock.
pub(crate) fn redact_urls_in(text: &str) -> String {
    let runs = redact_url_runs(text);
    let passwords = redact_debug_field(&runs, "password: Some(\"");
    let queries = redact_debug_field(&passwords, "query: Some(\"");
    redact_debug_field(&queries, "fragment: Some(\"")
}

fn redact_url_runs(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(sep) = rest.find("://") {
        let after = sep + "://".len();
        let tail = &rest[after..];
        let len = tail
            .find(|c: char| c.is_whitespace() || matches!(c, '"' | '<' | '>' | '`' | '\\'))
            .unwrap_or(tail.len());
        out.push_str(&rest[..after]);
        out.push_str(&redact_url_query(&tail[..len]));
        rest = &tail[len..];
    }
    out.push_str(rest);
    out
}

/// Replaces what a `Debug` string field holds, from the end of `marker` to the next `"`, which a
/// url never carries unencoded.
fn redact_debug_field(text: &str, marker: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut rest = text;
    while let Some(at) = rest.find(marker) {
        let start = at + marker.len();
        let tail = &rest[start..];
        out.push_str(&rest[..start]);
        out.push_str("<redacted>");
        rest = &tail[tail.find('"').unwrap_or(tail.len())..];
    }
    out.push_str(rest);
    out
}

/// Long enough for any real CDN hostname; the cap exists because the caller picks the length.
const REFUSED_HOST_MAX: usize = 64;

/// Bounded host only, never the full url: it reaches a refusal log from an untrusted source, and
/// `verr!` is not gated. Logging it verbatim would let a caller write unbounded text, escapes
/// intact, into the persistent log; a query would carry its credential there too. The host is what
/// makes an unexpected regional CDN reportable.
pub(crate) fn refused_host(url: &str) -> String {
    match url::Url::parse(url) {
        Ok(parsed) => {
            truncate_str(parsed.host_str().unwrap_or("no host"), REFUSED_HOST_MAX).to_string()
        }
        Err(_) => "unparseable url".to_string(),
    }
}

/// A network failure's text with the request URL removed. `reqwest::Error`'s `Display` appends the
/// URL with its query, and a media URL's query is a time-bounded CDN credential. This text does not
/// stay in a log: `MediaError` carries it into the renderer's JS realm, into TIDAL's telemetry, and
/// out over the Connect socket to every controller on the network. Every one of those sinks
/// branches off the same `String`; the URL has to go here, at its origin.
pub(crate) fn network_error_text(e: reqwest::Error) -> String {
    let e = anyhow::Error::new(e.without_url());
    // The causes are logged here and stay out of the text: one can name a host.
    crate::vprintln!("[NET]    {e:#}");
    e.to_string()
}

/// A deliberate refusal as a type, not a message: a classifier finds it anywhere in an error
/// chain, and a new refusal needs no list. `download::status_for` answers each with one status,
/// whatever raised it.
#[derive(Debug)]
pub(crate) struct Refused(pub(crate) &'static str);

impl std::fmt::Display for Refused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.0)
    }
}

impl std::error::Error for Refused {}

/// True for a package-manager install (sets `TIDALUNAR_MANAGED_INSTALL`): read-only
/// and self-managed. Skip the desktop self-install and the in-app updater.
pub(crate) fn is_managed_install() -> bool {
    managed_install_from(std::env::var("TIDALUNAR_MANAGED_INSTALL").ok().as_deref())
}

fn managed_install_from(value: Option<&str>) -> bool {
    matches!(value, Some(v) if !v.is_empty() && v != "0")
}

pub(crate) fn now_unix_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "../../tests/unit/util.rs"]
mod tests;
