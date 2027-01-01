//! Tests for `src/ui/token_filter/request/bearer.rs`, attached to it by `#[path]`.

use super::*;
use crate::ui::token_filter::request::fixture::{NONCE, generation, stored};

/// A bearer nonce resolves to the session's access token, or the header goes: the placeholder
/// never leaves, nor does a nonce's shape under any other scheme.
#[test]
fn a_bearer_nonce_is_resolved_or_the_header_is_stripped() {
    let live = stored(generation("new"), None, None);
    let in_basic = format!("Basic {NONCE}");
    for (header, with_session, without, why) in [
        (
            "Bearer luna_at_new",
            BearerFate::Substitute("Bearer real_at_new".into()),
            BearerFate::Strip,
            "a bearer nonce",
        ),
        (
            "Bearer real_token",
            BearerFate::Leave,
            BearerFate::Leave,
            "a real token",
        ),
        (
            in_basic.as_str(),
            BearerFate::Strip,
            BearerFate::Strip,
            "a nonce under another scheme",
        ),
    ] {
        let session = HeldTokens {
            user: Some(&live),
            app: None,
            user_live: true,
        };
        let nothing = HeldTokens {
            user: None,
            app: None,
            user_live: false,
        };
        assert_eq!(
            BearerFate::decide(header, &session, 0),
            with_session,
            "{why}"
        );
        assert_eq!(BearerFate::decide(header, &nothing, 0), without, "{why}");
    }
}
