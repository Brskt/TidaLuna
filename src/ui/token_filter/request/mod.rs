use cef::*;

use super::{ExchangeOrigin, carries_nonce_shape};
use crate::platform::secure_store::StoredTokenState;
use crate::ui::hosts::HostShape;
use crate::ui::nav::{Asker, AuthRoute, LoginProof, RequestUrl};
use crate::util::now_unix_secs;

mod bearer;
mod body;
mod grant;
mod nonce;

pub(super) use bearer::{drop_nonce_bearer, settle_authorization_header};
pub(super) use body::read_token_body;
#[cfg(test)]
pub(crate) use nonce::resolve_opaque_access;

use body::{TokenBody, exchange};
use grant::{TokenFate, decide};

const PATH_SESSION_HYDRATE: &str = "/api/session/hydrate";

/// Why a request to a token surface is cancelled instead of sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenRefusal {
    Unreadable,
    Oversize,
    NotUtf8,
    ControlByte,
    NonceMisplaced,
    UnknownGrant,
    ForeignKeys,
    BadRedirect,
    NoLoginProof,
    UpdateClientUnresolved,
    BodyNotReplaced,
    SessionHydrate,
    UnexpectedBody,
    NoRoute,
}

impl std::fmt::Display for TokenRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Unreadable => "its body is not one element of bytes",
            Self::Oversize => "its body is larger than a token request ever is",
            Self::NotUtf8 => "its body is not UTF-8",
            Self::ControlByte => "its body holds a control byte",
            Self::UnknownGrant => "it asks for a grant TIDAL's app never sends",
            Self::ForeignKeys => "client_credentials carries keys beyond its three",
            Self::BadRedirect => "its redirect_uri is not our callback, exactly once",
            Self::NoLoginProof => "its code is not the one the sign-in page returned",
            Self::NonceMisplaced => "a nonce sits outside the first refresh_token of a refresh",
            Self::UpdateClientUnresolved => {
                "update_client names no session holding a refresh token"
            }
            Self::BodyNotReplaced => "the rewritten body could not be attached",
            Self::SessionHydrate => "session/hydrate would carry a nonce to tidal.com",
            Self::UnexpectedBody => "it carries a body its route never sends",
            Self::NoRoute => "it names no sign-in route",
        })
    }
}

/// The document a token request comes from, read on its initiator.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TokenSender {
    /// A page on the sign-in hosts. Nothing of ours runs there and no nonce lives in its storage.
    /// A body it posts is not ours to read, and its shape is not known here.
    SignInPage,
    /// The desktop page, its plugins, or an initiator nothing names.
    App,
}

impl TokenSender {
    pub(crate) fn of(asker: Asker) -> Self {
        match asker {
            Asker::LoginHost => Self::SignInPage,
            Asker::Tidal | Asker::Foreign => Self::App,
        }
    }
}

/// What each sign-in route may carry, judged before any effect of the request: a logout carrying a
/// body is refused before it ends the session. The grant's body is judged with its sender.
pub(crate) fn route_body(route: AuthRoute, body: &TokenBody) -> Result<(), TokenRefusal> {
    match (route, body) {
        (AuthRoute::WebSessionLogout | AuthRoute::Profile, TokenBody::Absent) => Ok(()),
        (AuthRoute::WebSessionLogout | AuthRoute::Profile, _) => Err(TokenRefusal::UnexpectedBody),
        (AuthRoute::WebSessionCredentials, TokenBody::Bytes(_)) => Ok(()),
        (AuthRoute::WebSessionCredentials, TokenBody::Oversize) => Err(TokenRefusal::Oversize),
        (AuthRoute::WebSessionCredentials, _) => Err(TokenRefusal::Unreadable),
        (AuthRoute::TokenGrant | AuthRoute::LoginPage, _) => Ok(()),
        (AuthRoute::NotAuth | AuthRoute::Refused, _) => Err(TokenRefusal::NoRoute),
    }
}

fn any_pair_carries_a_nonce(form: &[u8]) -> bool {
    url::form_urlencoded::parse(form)
        .any(|(k, v)| carries_nonce_shape(&k) || carries_nonce_shape(&v))
}

/// The fate of a whole token-endpoint request. The endpoint reads the query before the body (a
/// nonce there is misplaced whatever the body holds). The sign-in page's requests are not ours
/// to rewrite: they leave as they came unless they carry a nonce, and never commit.
fn fate_of(
    query: Option<&str>,
    body: &TokenBody,
    sender: TokenSender,
    ts: Option<&StoredTokenState>,
    now: u64,
) -> TokenFate {
    if query.is_some_and(|q| any_pair_carries_a_nonce(q.as_bytes())) {
        return TokenFate::Withhold(TokenRefusal::NonceMisplaced);
    }
    match (sender, body) {
        (TokenSender::SignInPage, TokenBody::Bytes(bytes)) if any_pair_carries_a_nonce(bytes) => {
            TokenFate::Withhold(TokenRefusal::NonceMisplaced)
        }
        // Unread, it could carry a nonce: never sent as it came.
        (_, TokenBody::Oversize) => TokenFate::Withhold(TokenRefusal::Oversize),
        (TokenSender::SignInPage, _) => TokenFate::SignInPageAsSent,
        (TokenSender::App, TokenBody::Bytes(bytes)) => decide(bytes, ts, now),
        (TokenSender::App, TokenBody::Absent | TokenBody::Unreadable) => {
            TokenFate::Withhold(TokenRefusal::Unreadable)
        }
    }
}

/// A token-endpoint request after Rust's pass over its body.
pub(crate) struct PreparedTokenBody {
    /// The body to send in place of the page's, when Rust rewrote it.
    pub(crate) rewritten: Option<String>,
    /// The client the sent body names: a refresh token minted in reply is bound to it.
    pub(crate) client_id: Option<String>,
    /// The session the request leaves under, read in the section that picked its token: a logout
    /// between two reads would commit one account's reply into the next session.
    pub(crate) session_epoch: u64,
    /// What the answer may do once it arrives.
    pub(crate) origin: ExchangeOrigin,
    /// The sign-in return a code exchange was admitted on, spent when its answer commits.
    pub(crate) code: Option<LoginProof>,
}

/// A code exchange leaves only naming the sign-in return the main frame received: a plugin holds
/// no code of its own that TIDAL's page sent there.
fn admit_sign_in(fate: TokenFate, proves: impl FnOnce(Option<LoginProof>) -> bool) -> TokenFate {
    match fate {
        TokenFate::Reissue {
            origin: ExchangeOrigin::Code,
            code,
            ..
        } if !proves(code) => TokenFate::Withhold(TokenRefusal::NoLoginProof),
        fate => fate,
    }
}

pub(crate) enum PreparedToken {
    Send(PreparedTokenBody),
    Withhold(TokenRefusal),
}

/// The pass CEF's request filter runs on a token-endpoint request.
pub(crate) fn prepare_token_body(
    query: Option<&str>,
    body: &TokenBody,
    sender: TokenSender,
) -> PreparedToken {
    let now = now_unix_secs();
    // No AppState yet is no session: a nonce then names nothing to resolve to.
    let (fate, session_epoch) = crate::app_state::with_state(|state| {
        let fate = fate_of(query, body, sender, state.token_state.as_ref(), now);
        (
            admit_sign_in(fate, |code| state.proves_login(code)),
            state.session_epoch,
        )
    })
    .unwrap_or_else(|| {
        let fate = fate_of(query, body, sender, None, now);
        (admit_sign_in(fate, |_| false), 0)
    });
    let sent = |rewritten: Option<String>, client_id, origin, code| {
        PreparedToken::Send(PreparedTokenBody {
            rewritten,
            client_id,
            session_epoch,
            origin,
            code,
        })
    };
    match fate {
        TokenFate::Substitute(rewrite) => sent(
            Some(rewrite.body),
            rewrite.client_id,
            ExchangeOrigin::Substituted,
            None,
        ),
        TokenFate::Neutralise(emptied) => sent(Some(emptied), None, ExchangeOrigin::Inert, None),
        TokenFate::Reissue {
            body,
            client_id,
            origin,
            code,
        } => sent(Some(body), client_id, origin, code),
        TokenFate::SignInPageAsSent => sent(None, None, ExchangeOrigin::Inert, None),
        TokenFate::Withhold(why) => PreparedToken::Withhold(why),
    }
}

/// [`prepare_token_body`] on a request CEF is about to send to the token endpoint, Rust's body
/// swapped in. A body that cannot be swapped would leave as the page wrote it: held back instead.
pub(super) fn prepare_token_request(
    req: &mut Request,
    url: &RequestUrl,
    body: &TokenBody,
    sender: TokenSender,
) -> PreparedToken {
    let prepared = prepare_token_body(url.parsed().and_then(|u| u.query()), body, sender);
    if let PreparedToken::Send(PreparedTokenBody {
        rewritten: Some(new_body),
        ..
    }) = &prepared
        && !exchange(req, new_body)
    {
        return PreparedToken::Withhold(TokenRefusal::BodyNotReplaced);
    }
    prepared
}

/// A page request whose body carries a token for a surface that has no use for it: held back
/// whatever it carries, never resolved (the real token would go to tidal.com for a cookie the
/// system browser never reads).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum BodyTokenSurface {
    SessionHydrate,
}

impl BodyTokenSurface {
    pub(crate) fn of(method: &str, url: &RequestUrl) -> Option<Self> {
        let parsed = url.parsed()?;
        let on_apex = matches!(url.shape(), Some(HostShape::Name(name))
            if name.is(crate::ui::hosts::TidalDomain::Tidal.apex()));
        (method == "POST"
            && parsed.scheme() == "https"
            && on_apex
            && parsed.path() == PATH_SESSION_HYDRATE)
            .then_some(Self::SessionHydrate)
    }

    pub(crate) fn refusal(self) -> TokenRefusal {
        match self {
            Self::SessionHydrate => TokenRefusal::SessionHydrate,
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request/fixture.rs"]
mod fixture;
