//! This PC's own TIDAL session, for a track TIDAL locks for the phone's token.
//!
//! TIDAL picks a manifest by the client a token was issued to, and the iOS app's gets DRM alone. This
//! PC's session gets one it can read. It plays for a phone of the same account and no other: a guest
//! on the network must not listen on this PC's subscription.

use base64::Engine as _;

use crate::ui::nav::{HOST_API, PATH_CONTENT};

/// The server this PC's session asks.
pub(super) fn server() -> String {
    format!("https://{HOST_API}{PATH_CONTENT}")
}

/// This PC's access token, renewed once lapsed, for the account of `phone`'s token, which the
/// server `asked` answered. `Err` says why there is none.
pub(super) async fn token_for(asked: &str, phone: &str) -> Result<String, &'static str> {
    // Checked before any renewal: a phone of another account makes this PC ask TIDAL nothing.
    held_for(asked, phone)?;
    crate::ui::proactive_refresh::renew_lapsed_access_token().await;
    // Read and checked again: the session may have changed during the renewal.
    held_for(asked, phone)
}

/// The token held now, if it may be lent to `phone`.
fn held_for(asked: &str, phone: &str) -> Result<String, &'static str> {
    let own =
        crate::app_state::with_state(|state| state.lendable_access_token().map(str::to_owned));
    lend(own.flatten(), asked, phone)
}

/// Only called once `asked` has answered a request made with `phone`. At the server this PC asks,
/// that answer is TIDAL's check of the token; another path may answer a forged one.
fn lend(own: Option<String>, asked: &str, phone: &str) -> Result<String, &'static str> {
    if asked.trim_end_matches('/') != server() {
        return Err("the phone named another server than this PC's");
    }
    let own = own.ok_or("this PC is signed out of TIDAL")?;
    match (account_of(phone), account_of(&own)) {
        (Some(theirs), Some(ours)) if theirs == ours => Ok(own),
        (Some(_), Some(_)) => Err("the phone is on another TIDAL account than this PC"),
        _ => Err("a token names no TIDAL account to compare"),
    }
}

/// The account a TIDAL token was issued to, from its `uid` claim, a number or its text. The
/// signature is not checked.
fn account_of(token: &str) -> Option<String> {
    let claims = token.split('.').nth(1)?.trim_end_matches('=');
    let claims = base64::engine::general_purpose::URL_SAFE_NO_PAD
        .decode(claims)
        .ok()?;
    let claims: serde_json::Value = serde_json::from_slice(&claims).ok()?;
    match claims.get("uid")? {
        serde_json::Value::Number(uid) => Some(uid.to_string()),
        serde_json::Value::String(uid) if !uid.is_empty() => Some(uid.clone()),
        _ => None,
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/own_session.rs"]
mod tests;
