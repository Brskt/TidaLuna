//! Which held token a nonce stands for: one of the user's generations, or the app-level token.

use crate::app_state::AppToken;
use crate::platform::secure_store::{StoredTokenState, TokenGeneration};

/// The generation an opaque nonce names: `previous` while its window is open and the nonce is
/// one of its own, `current` for ANY other `luna_*`. A nonce only ever means "the current user's
/// token"; a raw opaque left on the wire would be rejected by TIDAL and leak the placeholder.
fn generation_named_by(
    ts: &StoredTokenState,
    now: u64,
    names_it: impl FnOnce(&TokenGeneration) -> bool,
) -> &TokenGeneration {
    match ts.previous.as_ref() {
        Some(prev)
            if names_it(prev) && ts.previous_valid_until.is_none_or(|until| now <= until) =>
        {
            prev
        }
        _ => &ts.current,
    }
}

/// The generation whose access token an opaque `luna_*` access nonce stands for on the wire.
/// The caller must have checked `is_opaque`; callers gate this on `token_state` = Some: a stray
/// opaque during a logged-out window resolves to nothing.
pub(crate) fn resolve_opaque_access<'a>(
    ts: &'a StoredTokenState,
    opaque: &str,
    now: u64,
) -> &'a TokenGeneration {
    generation_named_by(ts, now, |g| g.opaque_at == opaque)
}

/// Refresh-token counterpart of [`resolve_opaque_access`]: a `luna_*` the SDK persisted past our
/// two-entry window still maps to the current generation instead of leaving raw. A whole
/// generation, since its refresh token is only good with its own client.
pub(crate) fn resolve_opaque_refresh<'a>(
    ts: &'a StoredTokenState,
    opaque: &str,
    now: u64,
) -> &'a TokenGeneration {
    generation_named_by(ts, now, |g| g.opaque_rt == opaque)
}

pub(crate) struct HeldTokens<'a> {
    pub(crate) user: Option<&'a StoredTokenState>,
    pub(crate) app: Option<&'a AppToken>,
    /// A user session the page still runs under: an unknown nonce then means its current token.
    pub(crate) user_live: bool,
}

pub(crate) enum NonceTarget<'a> {
    User(&'a TokenGeneration),
    Application(&'a AppToken),
    /// Nothing held: the header goes, never the placeholder and never a request cancelled for it.
    Unresolvable,
}

impl<'a> NonceTarget<'a> {
    /// A nonce one of the user's generations minted resolves to it, and the app token's to the app
    /// token. An unknown one means the live user's current token, else the app token, which the
    /// page also holds without a user.
    pub(crate) fn of(held: &HeldTokens<'a>, nonce: &str, now: u64) -> Self {
        let named = held
            .user
            .map(|ts| resolve_opaque_access(ts, nonce, now))
            .filter(|generation| generation.opaque_at == nonce);
        if let Some(generation) = named {
            return Self::User(generation);
        }
        if let Some(app) = held.app.filter(|app| app.opaque_at == nonce) {
            return Self::Application(app);
        }
        match (held.user.filter(|_| held.user_live), held.app) {
            (Some(ts), _) => Self::User(&ts.current),
            (None, Some(app)) => Self::Application(app),
            (None, None) => Self::Unresolvable,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request/nonce.rs"]
mod tests;
