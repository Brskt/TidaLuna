//! Tests for `src/ui/token_filter/request/mod.rs`, attached to it by `#[path]`.

use super::fixture::{Fate, NONCE, REDIRECT, fate, generation_of, stored};
use super::*;

/// The endpoint reads the query before the body: a nonce there is held back, whatever the body.
/// A body CEF cannot hand over as bytes is held back too (what would leave is unread), as is no
/// body at all: no grant the app sends has none.
#[test]
fn a_nonce_in_the_query_and_an_unreadable_body_are_held_back() {
    let live = stored(generation_of("new", "store"), None, None);
    let refresh =
        TokenBody::Bytes(format!("grant_type=refresh_token&refresh_token={NONCE}").into_bytes());
    let query = format!("refresh_token={NONCE}");
    for (query, body, expected, why) in [
        (
            Some(query.as_str()),
            &refresh,
            Fate::Withhold(TokenRefusal::NonceMisplaced),
            "a nonce in the query and the body",
        ),
        (
            None,
            &TokenBody::Absent,
            Fate::Withhold(TokenRefusal::Unreadable),
            "no body at all",
        ),
        (
            None,
            &TokenBody::Unreadable,
            Fate::Withhold(TokenRefusal::Unreadable),
            "a blob, a stream or a file",
        ),
        (
            None,
            &TokenBody::Oversize,
            Fate::Withhold(TokenRefusal::Oversize),
            "a body larger than any token request",
        ),
        (None, &refresh, Fate::Substitute, "the SDK's refresh"),
    ] {
        assert_eq!(
            fate(&fate_of(query, body, TokenSender::App, Some(&live), 0)),
            expected,
            "{why}"
        );
    }
}

/// Nothing of ours runs on the sign-in page and no nonce lives in its storage: its posts leave as
/// they came, even a body CEF cannot hand over, and their answers never commit. A nonce is
/// still held back wherever it sits.
#[test]
fn only_the_sign_in_page_may_post_a_body_rust_does_not_rewrite() {
    let live = stored(generation_of("new", "store"), None, None);
    let sign_in = TokenSender::SignInPage;
    let password = TokenBody::Bytes(b"grant_type=password&username=u".to_vec());
    let carrying = TokenBody::Bytes(format!("x=1&code={NONCE}").into_bytes());
    for (query, body, expected, why) in [
        (
            None,
            &TokenBody::Unreadable,
            Fate::SignInPageAsSent,
            "a body CEF cannot hand over",
        ),
        (None, &TokenBody::Absent, Fate::SignInPageAsSent, "no body"),
        (
            None,
            &password,
            Fate::SignInPageAsSent,
            "a grant the app never sends",
        ),
        (
            None,
            &carrying,
            Fate::Withhold(TokenRefusal::NonceMisplaced),
            "a nonce in the body",
        ),
        (
            None,
            &TokenBody::Oversize,
            Fate::Withhold(TokenRefusal::Oversize),
            "a body too large to scan for a nonce",
        ),
    ] {
        assert_eq!(
            fate(&fate_of(query, body, sign_in, Some(&live), 0)),
            expected,
            "{why}"
        );
    }
    let prepared = prepare_token_body(None, &TokenBody::Unreadable, sign_in);
    assert!(
        matches!(
            prepared,
            PreparedToken::Send(PreparedTokenBody {
                rewritten: None,
                origin: ExchangeOrigin::Inert,
                ..
            })
        ),
        "the sign-in page's answer never commits"
    );
    for (asker, expected) in [
        (Asker::LoginHost, TokenSender::SignInPage),
        (Asker::Tidal, TokenSender::App),
        (Asker::Foreign, TokenSender::App),
    ] {
        assert_eq!(TokenSender::of(asker), expected, "{asker:?}");
    }
}

/// A code exchange leaves only naming the sign-in return held, by the digest of its own code; no
/// other request asks for one.
#[test]
fn a_code_exchange_leaves_only_naming_the_sign_in_return_held() {
    let code = format!("grant_type=authorization_code&code=the-code&{REDIRECT}");
    let returned = crate::ui::nav::LoginProof::of_code("the-code");
    let other = crate::ui::nav::LoginProof::of_code("another-code");
    let refresh = b"grant_type=refresh_token&refresh_token=real";
    for (body, held, expected, why) in [
        (
            code.as_bytes(),
            Some(returned),
            Fate::Reissue,
            "the return held",
        ),
        (
            code.as_bytes(),
            Some(other),
            Fate::Withhold(TokenRefusal::NoLoginProof),
            "another return",
        ),
        (refresh.as_slice(), None, Fate::Reissue, "not a sign-in"),
    ] {
        let admitted = admit_sign_in(decide(body, None, 0), |code| code.is_some() && code == held);
        assert_eq!(fate(&admitted), expected, "{why}");
    }
    match decide(code.as_bytes(), None, 0) {
        TokenFate::Reissue { code, .. } => assert_eq!(code, Some(returned)),
        _ => panic!("a code exchange is reissued"),
    }
}

/// The web-session exchange is armed only on a body Rust read: one too large to read is refused,
/// not forwarded with the response filter armed on it.
#[test]
fn the_web_session_exchange_needs_a_body_rust_read() {
    let route = AuthRoute::WebSessionCredentials;
    for (body, expected) in [
        (TokenBody::Bytes(b"{}".to_vec()), Ok(())),
        (TokenBody::Oversize, Err(TokenRefusal::Oversize)),
        (TokenBody::Unreadable, Err(TokenRefusal::Unreadable)),
        (TokenBody::Absent, Err(TokenRefusal::Unreadable)),
    ] {
        assert_eq!(route_body(route, &body), expected);
    }
}

/// Only TIDAL's own hydrate POST is the surface held back; nothing near it is.
#[test]
fn the_hydrate_surface_is_the_exact_post_and_nothing_near_it() {
    let u = |s: &str| RequestUrl::new(s.to_string());
    for (method, url, expected) in [
        ("POST", "https://tidal.com/api/session/hydrate", true),
        ("POST", "https://tidal.com/api/session/hydrate?x=1", true),
        ("GET", "https://tidal.com/api/session/hydrate", false),
        ("POST", "http://tidal.com/api/session/hydrate", false),
        (
            "POST",
            "https://desktop.tidal.com/api/session/hydrate",
            false,
        ),
        ("POST", "https://tidal.com./api/session/hydrate", false),
        ("POST", "https://tidal.com/api/session/hydrate/", false),
    ] {
        assert_eq!(
            BodyTokenSurface::of(method, &u(url)).is_some(),
            expected,
            "{method} {url}"
        );
    }
}
