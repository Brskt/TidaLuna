//! The helpers that the tests of `src/app_state/` share, attached once to its `mod.rs` by
//! `#[path]`.

use std::sync::Arc;

use super::AppState;
use crate::platform::secure_store::{ClientBinding, StoredTokenState, TokenGeneration};
use crate::player::Player;

/// A state whose current token generation is `prior`, in session 1.
pub(super) fn state_with_tokens(prior: Option<TokenGeneration>) -> AppState {
    let player = Player::new(|_| {}, tokio::runtime::Handle::current());
    let mut state = AppState::new(Arc::new(player));
    state.session_epoch = 1;
    state.token_state = prior.map(|current| StoredTokenState {
        current,
        previous: None,
        previous_valid_until: None,
    });
    state
}

pub(super) fn generation(refresh_token: &str, client_id: &str, version: u64) -> TokenGeneration {
    TokenGeneration {
        access_token: "old-at".into(),
        refresh_token: refresh_token.into(),
        opaque_at: "old-opaque-at".into(),
        opaque_rt: "old-opaque-rt".into(),
        version,
        access_expires: 0,
        user_id: None,
        granted_scopes: Vec::new(),
        client: ClientBinding::Proven(client_id.into()),
    }
}

pub(super) fn user_generation(user: Option<&str>) -> TokenGeneration {
    TokenGeneration {
        user_id: user.map(str::to_owned),
        ..generation("user-rt", "cid", 4)
    }
}
