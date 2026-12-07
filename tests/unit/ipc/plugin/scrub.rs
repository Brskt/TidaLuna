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
