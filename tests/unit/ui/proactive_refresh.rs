//! Tests for `src/ui/proactive_refresh.rs`, attached by `#[path]`.

use super::{RefreshVerdict, RefreshedTokens};

/// Only `400 invalid_grant` says the refresh token is dead, and only `401 invalid_client` that its
/// client is refused while it lives: an outage, a malformed request or an unreadable body erases
/// nothing. A 200 counts only with an access token in it.
#[test]
fn a_refresh_answer_is_dead_refused_or_fresh_only_as_its_status_and_body_say() {
    use RefreshVerdict::{ClientRefused, Dead, Fresh, Inconclusive};
    for (status, body, expected) in [
        (
            200,
            r#"{"access_token":"at","expires_in":3600}"#,
            Fresh(RefreshedTokens {
                access_token: "at".into(),
                refresh_token: None,
                expires_in: Some(3600),
                user_id: None,
                granted_scopes: vec![],
            }),
        ),
        (200, r#"{"expires_in":3600}"#, Inconclusive),
        (200, r#"{"access_token":""}"#, Inconclusive),
        (200, "not json", Inconclusive),
        (
            400,
            r#"{"status":400,"sub_status":1005,"error":"invalid_grant"}"#,
            Dead,
        ),
        (
            401,
            r#"{"status":401,"sub_status":1005,"error":"invalid_client","error_description":"This token was issued to another client"}"#,
            ClientRefused,
        ),
        (401, r#"{"error":"invalid_grant"}"#, Inconclusive),
        (400, r#"{"error":"invalid_request"}"#, Inconclusive),
        (
            400,
            r#"{"error_description":"invalid_grant"}"#,
            Inconclusive,
        ),
        (503, "", Inconclusive),
    ] {
        assert_eq!(
            RefreshVerdict::classify(status, body),
            expected,
            "{status} {body}"
        );
    }
}

/// A verdict printed in a log or a failed assertion shows no credential it carries.
#[test]
fn a_fresh_verdict_never_prints_its_tokens() {
    let verdict = RefreshVerdict::classify(
        200,
        r#"{"access_token":"secret-at","refresh_token":"secret-rt"}"#,
    );
    let printed = format!("{verdict:?}");
    assert!(printed.starts_with("Fresh("), "{printed}");
    assert!(!printed.contains("secret"), "{printed}");
}
