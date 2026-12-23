//! Tests for `src/util/mod.rs`, attached to it by `#[path]`.

use super::*;

#[test]
fn redact_url_query_replaces_a_query_or_a_fragment_and_leaves_a_plain_url() {
    for (url, expected) in [
        (
            "https://desktop.tidal.com/login/auth?code=abc123&state=xyz",
            "https://desktop.tidal.com/login/auth?<redacted>",
        ),
        (
            "https://desktop.tidal.com/cb#access_token=abc123",
            "https://desktop.tidal.com/cb?<redacted>",
        ),
        (
            "https://desktop.tidal.com/browse",
            "https://desktop.tidal.com/browse",
        ),
    ] {
        assert_eq!(redact_url_query(url), expected, "{url}");
    }
}

/// The url reaches a refusal log from an untrusted source and `verr!` is never level-gated:
/// logging it verbatim let a refused-call loop write attacker-chosen text (newlines, terminal
/// escapes) into the persistent log at LOGS=0. Only the host is kept, and only bounded: the query,
/// where a credential rides (the opaque `luna_*` nonce, an OAuth `code`), goes with the rest.
#[test]
fn a_refused_url_is_reduced_to_a_bounded_host_for_the_log() {
    let forged = "https://evil.test/x?t=luna_0123abcd\n2026-08-01 [AUTH] token=deadbeef";
    let logged = refused_host(forged);
    assert_eq!(logged, "evil.test");
    assert!(!logged.contains('\n'));

    let long = format!("https://{}.test/x", "a".repeat(300));
    assert!(refused_host(&long).len() <= 64);

    assert_eq!(refused_host("not a url"), "unparseable url");
}

/// `reqwest::Error`'s own `Display` appends the request URL, query included, and a media URL's
/// query is a time-bounded CDN credential. This text does not stay in a log: it rides
/// `MediaError` into the renderer's JS realm, into TIDAL's telemetry, and out over the Connect
/// socket to every controller on the network. The URL has to go at the string's origin.
#[tokio::test]
async fn a_network_error_carries_no_request_url() {
    let err = crate::state::CORE_CLIENT
        .get("http://127.0.0.1:1/seg.mp4?token=SECRET&exp=1")
        .send()
        .await
        .expect_err("port 1 refuses the connection");

    let text = network_error_text(err);
    assert!(!text.contains("SECRET"), "the credential survived: {text}");
    assert!(!text.contains("127.0.0.1"), "the url survived: {text}");
    // The causes go to the log alone: they can name a redirect's host and a certificate's names.
    assert_eq!(text, "error sending request");
}

/// hls.js logs each segment URL it fetches, and a TIDAL clip URL carries its CloudFront
/// signature in the query: a credential that must not reach the persistent console log.
#[test]
fn signed_segment_urls_lose_their_signature() {
    let line = "https://vmz-ad-cf.video.tidal.com/a/media_segment_1_0.ts?Policy=abc&Signature=d-e~f&Key-Pair-Id=K1&x=2 failed";
    assert_eq!(
        redact_signed_params(line),
        "https://vmz-ad-cf.video.tidal.com/a/media_segment_1_0.ts?Policy=<redacted>&Signature=<redacted>&Key-Pair-Id=<redacted>&x=2 failed"
    );
}
