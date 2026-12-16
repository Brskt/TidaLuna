//! Tests for `src/ipc/plugin/scrub.rs`, attached to it by `#[path]`.

use super::*;

#[test]
fn a_real_token_in_a_body_is_replaced_by_its_nonce() {
    let pairs = vec![(
        "real-access-token-1234".to_string(),
        "luna_aaaa".to_string(),
    )];
    let body = r#"{"leaked":"real-access-token-1234"}"#.to_string();
    let out = scrub_real_tokens_with(body, &pairs);
    assert!(!out.contains("real-access-token-1234"), "{out}");
    assert!(out.contains("luna_aaaa"), "{out}");
}

/// A body that is not UTF-8 is sent as base64, where a search of the reply's JSON finds nothing.
#[test]
fn a_real_token_in_a_binary_reply_never_reaches_the_plugin() {
    use base64::Engine as _;
    let pairs = vec![(
        "real-access-token-1234".to_string(),
        "luna_aaaa".to_string(),
    )];
    let mut reply = PluginReply {
        status: reqwest::StatusCode::OK,
        url: "https://x.example/?t=real-access-token-1234".to_string(),
        headers: vec![("x-echo".to_string(), "real-access-token-1234".to_string())],
        body: b"\xff\xfereal-access-token-1234\x80".to_vec(),
    };
    scrub_reply_with(&mut reply, &pairs);

    let json: serde_json::Value = serde_json::from_str(&reply.into_json().unwrap()).unwrap();
    let body = base64::engine::general_purpose::STANDARD
        .decode(json["bodyBase64"].as_str().unwrap())
        .unwrap();
    assert_eq!(body, b"\xff\xfeluna_aaaa\x80");
    assert_eq!(json["url"], "https://x.example/?t=luna_aaaa");
    assert_eq!(
        json["headers"],
        serde_json::json!([["x-echo", "luna_aaaa"]])
    );
}

#[test]
fn a_real_token_in_the_url_or_the_payload_is_a_leak() {
    let pairs = vec![(
        "real-access-token-1234".to_string(),
        "luna_aaaa".to_string(),
    )];
    assert!(leaks_real_token_with(
        "https://x.example/?t=real-access-token-1234",
        None,
        &pairs
    ));
    assert!(leaks_real_token_with(
        "https://x.example/",
        Some(r#"{"headers":{"authorization":"Bearer real-access-token-1234"}}"#),
        &pairs
    ));
    assert!(!leaks_real_token_with(
        "https://x.example/",
        Some(r#"{"body":"luna_aaaa"}"#),
        &pairs
    ));
}
