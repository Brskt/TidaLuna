//! What the tests of `src/ui/token_filter/request/` share, attached once to its `mod.rs` by
//! `#[path]`.

use super::{TokenFate, TokenRefusal};
use crate::platform::secure_store::ClientBinding;

pub(super) fn generation(tag: &str) -> crate::platform::secure_store::TokenGeneration {
    crate::platform::secure_store::TokenGeneration {
        access_token: format!("real_at_{tag}"),
        refresh_token: format!("real_rt_{tag}"),
        opaque_at: format!("luna_at_{tag}"),
        opaque_rt: format!("luna_rt_{tag}"),
        version: 1,
        access_expires: u64::MAX,
        user_id: None,
        granted_scopes: vec![],
        client: ClientBinding::Proven("cid".into()),
    }
}

pub(super) fn stored(
    current: crate::platform::secure_store::TokenGeneration,
    previous: Option<crate::platform::secure_store::TokenGeneration>,
    previous_valid_until: Option<u64>,
) -> crate::platform::secure_store::StoredTokenState {
    crate::platform::secure_store::StoredTokenState {
        current,
        previous,
        previous_valid_until,
    }
}

pub(super) fn generation_of(
    tag: &str,
    client_id: &str,
) -> crate::platform::secure_store::TokenGeneration {
    crate::platform::secure_store::TokenGeneration {
        client: ClientBinding::Proven(client_id.into()),
        ..generation(tag)
    }
}

/// Our callback, as the SDK sends it in a code exchange.
pub(super) const REDIRECT: &str = "redirect_uri=tidal%3A%2F%2Flogin%2Fauth";

pub(super) const NONCE: &str = "luna_0123456789abcdef0123456789abcdef";
pub(super) const NONCE_2: &str = "luna_fedcba9876543210fedcba9876543210";

/// `TokenFate` without its payloads, comparable in a table.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Fate {
    Substitute,
    Neutralise,
    Reissue,
    SignInPageAsSent,
    Withhold(TokenRefusal),
}

pub(super) fn fate(decided: &TokenFate) -> Fate {
    match decided {
        TokenFate::Substitute(_) => Fate::Substitute,
        TokenFate::Neutralise(_) => Fate::Neutralise,
        TokenFate::Reissue { .. } => Fate::Reissue,
        TokenFate::SignInPageAsSent => Fate::SignInPageAsSent,
        TokenFate::Withhold(why) => Fate::Withhold(*why),
    }
}
