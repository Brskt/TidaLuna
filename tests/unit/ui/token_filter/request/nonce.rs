//! Tests for `src/ui/token_filter/request/nonce.rs`, attached to it by `#[path]`.

use super::*;
use crate::ui::token_filter::request::fixture::{generation, stored};

/// An opaque_rt the SDK held past our window must resolve to the current real refresh token,
/// never leave raw.
#[test]
fn an_opaque_refresh_resolves_to_its_generation_within_the_window_else_the_current_one() {
    let windowed = stored(generation("new"), Some(generation("old")), Some(100));
    let alone = stored(generation("new"), None, None);
    for (state, opaque, now, expected) in [
        (&windowed, "luna_rt_ancient", 50, "real_rt_new"),
        (&windowed, "luna_rt_old", 50, "real_rt_old"),
        (&windowed, "luna_rt_old", 200, "real_rt_new"),
        (&alone, "luna_rt_whatever", 0, "real_rt_new"),
    ] {
        assert_eq!(
            resolve_opaque_refresh(state, opaque, now).refresh_token,
            expected,
            "{opaque} at {now}"
        );
    }
}

/// Which token an access nonce stands for. A nonce one of them minted names it exactly; an
/// unknown one means the live user's current token, else the app token, else nothing, and the
/// header then goes rather than the placeholder.
#[test]
fn an_access_nonce_resolves_to_the_token_that_minted_it_else_by_who_is_live() {
    let user = stored(generation("new"), Some(generation("old")), Some(100));
    let app = AppToken {
        opaque_at: "luna_at_app".into(),
        access_token: "real_at_app".into(),
    };
    let target = |user_state, app_state, user_live, nonce: &str| {
        let held = HeldTokens {
            user: user_state,
            app: app_state,
            user_live,
        };
        match NonceTarget::of(&held, nonce, 50) {
            NonceTarget::User(generation) => generation.access_token.clone(),
            NonceTarget::Application(app) => app.access_token.clone(),
            NonceTarget::Unresolvable => "stripped".into(),
        }
    };
    for (user_state, app_state, user_live, nonce, expected, why) in [
        (
            Some(&user),
            Some(&app),
            true,
            "luna_at_new",
            "real_at_new",
            "the current generation's nonce",
        ),
        (
            Some(&user),
            Some(&app),
            true,
            "luna_at_old",
            "real_at_old",
            "the previous one, in its window",
        ),
        (
            Some(&user),
            Some(&app),
            true,
            "luna_at_app",
            "real_at_app",
            "the app token's nonce",
        ),
        (
            Some(&user),
            Some(&app),
            true,
            "luna_at_unknown",
            "real_at_new",
            "unknown, a live user",
        ),
        (
            Some(&user),
            Some(&app),
            false,
            "luna_at_new",
            "real_at_new",
            "a held session's own nonce",
        ),
        (
            Some(&user),
            Some(&app),
            false,
            "luna_at_unknown",
            "real_at_app",
            "unknown, the user held",
        ),
        (
            Some(&user),
            None,
            false,
            "luna_at_unknown",
            "stripped",
            "unknown, held, no app token",
        ),
    ] {
        assert_eq!(
            target(user_state, app_state, user_live, nonce),
            expected,
            "{why}"
        );
    }
}
