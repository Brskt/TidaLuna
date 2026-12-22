//! Tests for `src/connect/receiver/queue/own_session.rs`, attached to it by `#[path]`.

use serde_json::json;

use super::*;

/// A token as TIDAL issues it, holding `claims`; `mark` tells two of one account apart.
fn token(claims: serde_json::Value, mark: &str) -> String {
    let part = |text: &str| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(text);
    format!("{}.{}.{mark}", part("{}"), part(&claims.to_string()))
}

/// Two accounts that cannot be read do not match, and a token another server answered is not
/// trusted.
#[test]
fn this_pcs_session_is_lent_to_its_own_account_alone() {
    let own = token(json!({ "uid": 42 }), "pc");
    let api = "https://api.tidal.com/v1";
    for same in [json!({ "uid": 42 }), json!({ "uid": "42" })] {
        let phone = token(same, "phone");
        assert_eq!(lend(Some(own.clone()), api, &phone), Ok(own.clone()));
    }

    for (own, asked, phone) in [
        (own.clone(), api, token(json!({ "uid": 43 }), "phone")),
        (token(json!({}), "pc"), api, token(json!({}), "phone")),
        ("opaque".to_string(), api, "opaque".to_string()),
        (own.clone(), "https://api.tidal.com/v2", own),
    ] {
        assert!(
            lend(Some(own.clone()), asked, &phone).is_err(),
            "{own}, {asked}, {phone}"
        );
    }
}

/// The page, which plugins read, gets the key of this account's devices, never a guest's.
#[test]
fn a_device_is_known_by_its_key_on_this_pcs_account_alone() {
    let own = Some(token(json!({ "uid": 42 }), "pc"));
    let phone = |uid| token(json!({ "uid": uid, "cuk": "a-key" }), "phone");

    let known = known_device(own.clone(), &server(), &phone(42));
    assert!(known == Some(DeviceKey::new("a-key")));
    assert!(known_device(own, &server(), &phone(43)).is_none());
}
