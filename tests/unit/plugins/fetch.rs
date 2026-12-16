//! Tests for `src/plugins/fetch.rs`, attached to it by `#[path]`.

use super::*;

/// A true verdict attaches the session's real access token to the outgoing request.
/// This path is IPC straight into reqwest, never Blink; no mixed-content check upgrades or blocks
/// plaintext, which would put the live credential on the wire.
#[test]
fn the_real_token_goes_only_to_tidal_https_urls() {
    for (url, expected) in [
        ("https://api.tidal.com/v1/tracks/12345", true),
        ("https://api.tidalhifi.com/v1/tracks/12345", true),
        ("https://listen.tidal.com/v1/tracks", true),
        ("https://desktop.tidal.com/v1/tracks/123", true),
        (
            "https://openapi.tidal.com/v2/tracks?filter[isrc]=US1234",
            true,
        ),
        ("https://api.tidal.com:443/v1/tracks", true),
        ("https://example.com/api", false),
        ("https://evil.com/api.tidal.com", false),
        ("not-a-url", false),
        ("http://api.tidal.com/v1/tracks/12345", false),
        ("http://listen.tidal.com/v1/tracks", false),
        ("http://api.tidal.com:80/v1/tracks", false),
    ] {
        assert_eq!(is_tidal_api(url), expected, "{url:?}");
    }
}

/// The reply's cap judges a text body by this count before any copy: one short of what serde_json
/// writes lets a body dense in control characters grow past the cap in memory.
#[test]
fn the_escaped_length_is_what_serde_json_writes() {
    for body in ["\"\\\x08\t\n\x0c\r", "\x00\x01\x1f\x7f", "é😀"] {
        let written = serde_json::to_string(body).unwrap();
        assert_eq!(escaped_len(body), written.len() as u64 - 2, "{body:?}");
    }
}

fn reply(headers: &reqwest::header::HeaderMap, body: &[u8]) -> serde_json::Value {
    let reply = PluginReply {
        status: reqwest::StatusCode::OK,
        url: "https://example.com/".to_string(),
        headers: header_lines(headers),
        body: body.to_vec(),
    };
    serde_json::from_str(&reply.into_json().unwrap()).unwrap()
}

/// A plugin reads its next page off `Link`: kept once, a repeated header loses every line but one
/// without an error.
#[test]
fn a_repeated_response_header_reaches_the_plugin_once_per_line() {
    let mut headers = reqwest::header::HeaderMap::new();
    for (name, value) in [("link", "<a>"), ("vary", "x"), ("link", "<b>")] {
        headers.append(name, value.parse().unwrap());
    }
    assert_eq!(
        reply(&headers, b"")["headers"],
        serde_json::json!([["link", "<a>"], ["link", "<b>"], ["vary", "x"]])
    );
}

/// An image decoded as text arrives as another file, with no error for the plugin to see.
#[test]
fn a_body_that_is_not_utf8_reaches_the_plugin_byte_for_byte() {
    let bytes: Vec<u8> = (0..=255).collect();
    let binary = reply(&reqwest::header::HeaderMap::new(), &bytes);
    let sent = base64::engine::general_purpose::STANDARD
        .decode(binary["bodyBase64"].as_str().unwrap())
        .unwrap();
    assert_eq!(sent, bytes);
    assert_eq!(binary.get("body"), None);
}

/// A text under the byte cap can still exceed the reply's cap once escaped.
#[test]
fn a_text_body_that_escapes_past_the_cap_is_refused() {
    let dense = vec![0x01; MAX_REPLY_JSON as usize / 6 + 1];
    assert!(dense.len() < MAX_REPLY_BODY);
    assert!(ReplyBody::of(&dense).is_err());
}
