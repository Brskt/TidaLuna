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

/// The reply's cap judges a body by this count before any copy: one short of what serde_json
/// writes lets a body dense in control characters, or not UTF-8, grow past the cap in memory.
#[test]
fn the_escaped_length_is_what_serde_json_writes() {
    for body in [
        b"\"\\\x08\t\n\x0c\r".as_slice(),
        b"\x00\x01\x1f\x7f",
        "é😀".as_bytes(),
        b"\xff\xfe cut \xc3",
    ] {
        let written = serde_json::to_string(&String::from_utf8_lossy(body)).unwrap();
        assert_eq!(
            escaped_len(body),
            written.len() as u64 - 2,
            "{}",
            String::from_utf8_lossy(body)
        );
    }
}
