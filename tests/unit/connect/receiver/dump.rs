//! Tests for `src/connect/receiver/dump.rs`, attached to it by `#[path]`.

use serde_json::json;

use super::*;

/// A log is sent around to be read: whatever signs a request as the account stays out of it, in a
/// field, in a text holding JSON, in a header line or in a url. The rest is there to be read.
#[test]
fn a_message_is_dumped_without_what_signs_a_request() {
    let message = json!({
        "command": "loadCloudQueue",
        "sessionCredential": "SECRET",
        "contentServerInfo": {
            "serverUrl": "https://api.tidal.com/v1",
            "authInfo": { "headerAuth": "Bearer SECRET", "oauthParameters": { "accessToken": "SECRET" } },
            "httpHeaderFields": ["X-Any: SECRET"],
            "queryParameters": { "audioquality": "HI_RES", "refresh_token": "SECRET" },
        },
        "mediaInfo": {
            "itemId": "i-1",
            "srcUrl": "https://h/track.flac?token=SECRET",
            "customData": "{\"audioQuality\":\"LOSSLESS\",\"accessToken\":\"SECRET\"}",
        },
        "details": [
            "Authorization: bearer SECRET",
            "eyJhbGciOi.SECRET.SECRET",
            r#"{"x":"{\"y\":\"SECRET\"}"}"#,
            "grant_type=refresh_token&refresh_token=SECRET",
            "https://h/cb#SECRET",
        ],
    });

    let dump = Dump(&message).to_string();

    assert!(!dump.contains("SECRET"), "{dump}");
    for kept in ["loadCloudQueue", "LOSSLESS"] {
        assert!(dump.contains(kept), "{kept} missing from {dump}");
    }
}
