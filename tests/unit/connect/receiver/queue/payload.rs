//! Tests for `src/connect/receiver/queue/payload.rs`, attached to it by `#[path]`.

use super::*;
use crate::connect::receiver::queue::http;

/// The refusal is logged, and a value may be a token.
#[test]
fn a_refused_server_info_names_the_field_never_its_value() {
    for (payload, fault) in [
        (
            serde_json::json!({"serverUrl": "u", "authInfo": {"oauthServerInfo": {
                "authInfo": {"oauthParameters": {"refreshToken": "tok-SECRET"}}}}}),
            "authInfo.oauthServerInfo.authInfo.oauthParameters: no accessToken",
        ),
        (
            serde_json::json!({"serverUrl": "u", "httpHeaderFields": "tok-SECRET"}),
            "httpHeaderFields: found string",
        ),
    ] {
        assert_eq!(
            parse_payload::<ServerInfo>(&payload).err().as_deref(),
            Some(fault)
        );
    }
}

/// TIDAL's iOS app sends no refresh token.
#[test]
fn a_server_info_from_the_ios_app_is_adopted() {
    let payload = serde_json::json!({"serverUrl": "u", "authInfo": {"oauthServerInfo": {
        "authInfo": {"oauthParameters": {"accessToken": "at"}}}}});
    let info = parse_payload::<ServerInfo>(&payload).expect("refused");
    assert_eq!(http::resolve_auth_header(&info), "Bearer at");
}
