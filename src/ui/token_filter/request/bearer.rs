//! The `Authorization` header of a request: a nonce in it is resolved or removed, never sent.

use cef::*;

use super::nonce::{HeldTokens, NonceTarget};
use crate::ui::token_filter::{carries_nonce_shape, is_opaque, userfree_to_string};
use crate::util::now_unix_secs;

const AUTHORIZATION: &str = "Authorization";

/// What leaves in the `Authorization` header of a request to a TIDAL API host.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum BearerFate {
    /// The full header value to send: the nonce resolved to its generation's access token.
    Substitute(String),
    /// A nonce that resolves to nothing: the header goes, rather than the placeholder.
    Strip,
    Leave,
}

impl BearerFate {
    /// The scheme matches without case and the value is read trimmed; any header still carrying a
    /// nonce's shape that this does not resolve is stripped.
    pub(crate) fn decide(header: &str, held: &HeldTokens, now: u64) -> Self {
        let Some(opaque) = bearer_value(header).filter(|v| is_opaque(v)) else {
            return if carries_nonce_shape(header) {
                Self::Strip
            } else {
                Self::Leave
            };
        };
        let token = match NonceTarget::of(held, opaque, now) {
            NonceTarget::User(generation) => &generation.access_token,
            NonceTarget::Application(app) => &app.access_token,
            NonceTarget::Unresolvable => return Self::Strip,
        };
        Self::Substitute(format!("Bearer {token}"))
    }
}

fn bearer_value(header: &str) -> Option<&str> {
    let ows = |c: char| c == ' ' || c == '\t';
    let (scheme, value) = header.trim_matches(ows).split_once(ows)?;
    scheme
        .eq_ignore_ascii_case("bearer")
        .then(|| value.trim_matches(ows))
}

/// Settles the `Authorization` header of a request about to leave. `false` when a header that had
/// to go could not be removed: the caller cancels the request rather than send the nonce.
pub(in crate::ui::token_filter) fn settle_authorization_header(req: &mut Request) -> bool {
    let name = CefString::from(AUTHORIZATION);
    let header = userfree_to_string(&req.header_by_name(Some(&name)));
    if header.is_empty() {
        return true;
    }
    let now = now_unix_secs();
    let fate = crate::app_state::with_state(|state| {
        let held = HeldTokens {
            user: state.token_state.as_ref(),
            app: state.app_token.as_ref(),
            user_live: state.token_state.is_some()
                && state.page.user() != crate::app_state::PageUser::SignedOut,
        };
        BearerFate::decide(&header, &held, now)
    })
    .unwrap_or_else(|| {
        let nothing = HeldTokens {
            user: None,
            app: None,
            user_live: false,
        };
        BearerFate::decide(&header, &nothing, now)
    });
    match fate {
        BearerFate::Leave => true,
        BearerFate::Substitute(value) => {
            req.set_header_by_name(Some(&name), Some(&CefString::from(value.as_str())), 1);
            true
        }
        BearerFate::Strip => strip_header(req, AUTHORIZATION),
    }
}

/// A sign-in route other than the profile has no use for a bearer of ours: one carrying a nonce's
/// shape is removed, never resolved. `false` when it could not be removed.
pub(in crate::ui::token_filter) fn drop_nonce_bearer(req: &mut Request) -> bool {
    let header = userfree_to_string(&req.header_by_name(Some(&CefString::from(AUTHORIZATION))));
    if !carries_nonce_shape(&header) {
        return true;
    }
    crate::verr!("[AUTH] a nonce bearer on a sign-in route was removed");
    strip_header(req, AUTHORIZATION)
}

/// Rewrites the whole header map without `name`, compared without case, then reads it back: a
/// header still there after the rewrite is a failure, never assumed gone.
fn strip_header(req: &mut Request, name: &str) -> bool {
    use crate::ui::cef_collections::HeaderMap;
    let (Some(mut headers), Some(mut kept)) = (HeaderMap::new(), HeaderMap::new()) else {
        return false;
    };
    headers.with_cef(|map| req.header_map(Some(map)));
    let Some(entries) = headers.entries() else {
        return false;
    };
    for (key, value) in entries {
        if key.eq_ignore_ascii_case(name) {
            continue;
        }
        if !kept.append(&key, &value) {
            return false;
        }
    }
    kept.with_cef(|map| req.set_header_map(Some(map)));
    userfree_to_string(&req.header_by_name(Some(&CefString::from(name)))).is_empty()
}

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request/bearer.rs"]
mod tests;
