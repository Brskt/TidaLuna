//! The grant a token request asks for, and what leaves in place of the page's body.

use super::TokenRefusal;
use super::nonce::resolve_opaque_refresh;
use crate::platform::secure_store::StoredTokenState;
use crate::ui::nav::LoginProof;
use crate::ui::token_filter::{ExchangeOrigin, carries_nonce_shape, is_opaque};

/// A refresh as Rust sends it: the body, and the client that body names.
pub(crate) struct RefreshRewrite {
    pub(crate) body: String,
    pub(crate) client_id: Option<String>,
}

/// The keys each grant may send. Anything else is dropped, `scope` among them on a refresh: the
/// server answers with the scope the token was granted.
const REFRESH_KEYS: [&str; 4] = ["client_id", "client_secret", "grant_type", "refresh_token"];
const CODE_KEYS: [&str; 8] = [
    "client_id",
    "client_secret",
    "client_unique_key",
    "code",
    "code_verifier",
    "grant_type",
    "redirect_uri",
    "scope",
];
/// Exactly these, each once: an extra key on the grant that mints the app token is refused.
const CLIENT_CREDENTIALS_KEYS: [&str; 3] = ["client_id", "client_secret", "grant_type"];

/// A token body's pairs, percent-decoded, in the order the page sent them: parsed once, read by
/// every judgement of the body.
pub(super) struct Form(Vec<(String, String)>);

impl Form {
    pub(super) fn of(body: &[u8]) -> Self {
        Self(
            url::form_urlencoded::parse(body)
                .map(|(k, v)| (k.into_owned(), v.into_owned()))
                .collect(),
        )
    }

    /// The value of `key`'s first occurrence, the one the endpoint reads.
    fn first(&self, key: &str) -> Option<&str> {
        self.0
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }
}

/// A token request normalised by Rust: a grant it knows, each allowed key's first occurrence (the
/// one the endpoint reads), in the order the page sent them. The page's bytes never leave: Rust
/// encodes this.
pub(crate) struct GrantRequest {
    grant: RequestedGrant,
    pairs: Vec<(String, String)>,
}

impl GrantRequest {
    pub(crate) fn parse(form: &Form) -> Result<Self, TokenRefusal> {
        let all = &form.0;
        let grant = RequestedGrant::of(form.first("grant_type"));
        let allowed: &[&str] = match grant {
            RequestedGrant::Refresh | RequestedGrant::UpdateClient => &REFRESH_KEYS,
            RequestedGrant::AuthorizationCode => {
                let mut uris = all.iter().filter(|(k, _)| k == "redirect_uri");
                match (uris.next(), uris.next()) {
                    (Some((_, uri)), None) if is_our_redirect(uri) => {}
                    _ => return Err(TokenRefusal::BadRedirect),
                }
                &CODE_KEYS
            }
            RequestedGrant::ClientCredentials => {
                let exact = all.len() == CLIENT_CREDENTIALS_KEYS.len()
                    && CLIENT_CREDENTIALS_KEYS
                        .iter()
                        .all(|key| all.iter().filter(|(k, _)| k == key).count() == 1);
                if !exact {
                    return Err(TokenRefusal::ForeignKeys);
                }
                &CLIENT_CREDENTIALS_KEYS
            }
            RequestedGrant::Other => return Err(TokenRefusal::UnknownGrant),
        };
        // Filtered before the first-occurrence pass: that pass then scans at most `allowed`, not
        // every key the page sent.
        let mut pairs: Vec<(String, String)> = Vec::with_capacity(allowed.len());
        for (key, value) in all {
            if allowed.contains(&key.as_str()) && !pairs.iter().any(|(seen, _)| seen == key) {
                pairs.push((key.clone(), value.clone()));
            }
        }
        Ok(Self { grant, pairs })
    }

    fn first(&self, key: &str) -> Option<&str> {
        self.pairs
            .iter()
            .find(|(k, _)| k == key)
            .map(|(_, v)| v.as_str())
    }

    /// The `client_id` the endpoint reads, its first occurrence, when not empty: a refresh token
    /// minted in reply is bound to it.
    pub(crate) fn client_id(&self) -> Option<&str> {
        self.first("client_id").filter(|c| !c.is_empty())
    }

    pub(crate) fn encode(&self) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &self.pairs {
            out.append_pair(key, value);
        }
        out.finish()
    }

    /// The refresh with its token sent empty: TIDAL answers it with a 400 the SDK treats as a
    /// sign-out.
    fn emptied(&self) -> String {
        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &self.pairs {
            out.append_pair(key, if key == "refresh_token" { "" } else { value });
        }
        out.finish()
    }

    /// Rebuilds a refresh the page sent with a `luna_*` refresh token, from the one generation
    /// that nonce names; `None` when no generation holding a refresh token completes it.
    ///
    /// The token is bound to the client that minted it; that generation's client is sent
    /// whatever the page asked, and a secret meant for the page's client stays behind.
    /// `update_client`, the SDK's migration to the page's client, leaves as a plain refresh. Sent
    /// as such, it carried our placeholder and the SDK retried it forever without logging out.
    pub(crate) fn substitute_refresh(
        &self,
        ts: Option<&StoredTokenState>,
        now: u64,
    ) -> Option<RefreshRewrite> {
        self.grant.sdk_exit()?;
        let opaque = self.first("refresh_token").filter(|rt| is_opaque(rt))?;
        let generation = resolve_opaque_refresh(ts?, opaque, now);
        // An app-level generation holds no refresh token: an empty one would be refused all the
        // same.
        if generation.refresh_token.is_empty() {
            return None;
        }

        let asked = self.client_id();
        let update_client = self.grant == RequestedGrant::UpdateClient;
        let sent = generation
            .client
            .for_page_refresh(asked, update_client)
            .map(str::to_owned);
        let client_changed = asked != sent.as_deref();

        let mut out = url::form_urlencoded::Serializer::new(String::new());
        for (key, value) in &self.pairs {
            match key.as_str() {
                "grant_type" => {
                    out.append_pair(key, "refresh_token");
                }
                "refresh_token" => {
                    out.append_pair(key, &generation.refresh_token);
                }
                "client_id" => {
                    if let Some(client) = &sent {
                        out.append_pair(key, client);
                    }
                }
                "client_secret" if client_changed => {}
                _ => {
                    out.append_pair(key, value);
                }
            }
        }
        if self.first("client_id").is_none()
            && let Some(client) = &sent
        {
            out.append_pair("client_id", client);
        }
        Some(RefreshRewrite {
            body: out.finish(),
            client_id: sent,
        })
    }
}

/// The `redirect_uri` of a sign-in: our callback, read exactly as written (the parser drops
/// surrounding whitespace and tabs, which `as_str` then gives away). A query passes: it holds
/// TIDAL's own route parameters (`?album=<id>`).
fn is_our_redirect(value: &str) -> bool {
    let Ok(url) = url::Url::parse(value) else {
        return false;
    };
    url.as_str() == value
        && url.scheme() == "tidal"
        && url.host_str() == Some("login")
        && url.path() == "/auth"
        && url.username().is_empty()
        && url.password().is_none()
        && url.port().is_none()
        && url.fragment().is_none()
}

/// The grant a token request asks for, read on its first `grant_type` as the endpoint reads it.
/// Asked, never believed: what the answer is allowed to commit is not decided here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequestedGrant {
    Refresh,
    UpdateClient,
    AuthorizationCode,
    ClientCredentials,
    Other,
}

/// What the SDK does when its refresh comes back refused.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SdkExit {
    /// A refused `refresh_token` signs the page out: an emptied one ends the session cleanly.
    LogsOut,
    /// A refused `update_client` is retried forever: sending it at all only feeds the loop.
    Retries,
}

impl RequestedGrant {
    fn of(grant_type: Option<&str>) -> Self {
        match grant_type {
            Some("refresh_token") => Self::Refresh,
            Some("update_client") => Self::UpdateClient,
            Some("authorization_code") => Self::AuthorizationCode,
            Some("client_credentials") => Self::ClientCredentials,
            _ => Self::Other,
        }
    }

    /// `None` for a grant that never carries one of our refresh nonces.
    pub(crate) fn sdk_exit(self) -> Option<SdkExit> {
        match self {
            Self::Refresh => Some(SdkExit::LogsOut),
            Self::UpdateClient => Some(SdkExit::Retries),
            Self::AuthorizationCode | Self::ClientCredentials | Self::Other => None,
        }
    }

    /// What the answer to a request Rust sent without substituting a nonce may do. A refresh
    /// without our nonce names no generation of ours: its answer never commits.
    fn unsubstituted_origin(self) -> ExchangeOrigin {
        match self {
            Self::Refresh | Self::UpdateClient | Self::Other => ExchangeOrigin::Inert,
            Self::AuthorizationCode => ExchangeOrigin::Code,
            Self::ClientCredentials => ExchangeOrigin::ClientCredentials,
        }
    }
}

/// What leaves for the token endpoint in place of the page's request.
pub(crate) enum TokenFate {
    /// A nonce resolved: the refresh leaves as Rust rebuilt it.
    Substitute(RefreshRewrite),
    /// A nonce that resolves to nothing, on a refresh: the token is sent empty, the endpoint
    /// refuses it and the SDK signs out.
    Neutralise(String),
    /// No nonce: the request leaves as Rust re-encoded it, its answer limited by its grant. A code
    /// exchange names the code it carries.
    Reissue {
        body: String,
        client_id: Option<String>,
        origin: ExchangeOrigin,
        code: Option<LoginProof>,
    },
    /// The sign-in page's own request leaves as it came, and its answer never commits.
    SignInPageAsSent,
    Withhold(TokenRefusal),
}

/// The decision on a token-endpoint body. Keys and values are scanned percent-decoded, a body that
/// is not UTF-8 included: a nonce is found by its shape wherever it sits, and only the first
/// `refresh_token` of a refresh may carry one, which is then resolved, emptied or held back. What
/// leaves is always Rust's own encoding of a grant it knows.
pub(crate) fn decide(body: &[u8], ts: Option<&StoredTokenState>, now: u64) -> TokenFate {
    let form = Form::of(body);
    let pairs = &form.0;
    let exit = RequestedGrant::of(form.first("grant_type")).sdk_exit();
    let carrier = exit
        .and(pairs.iter().position(|(k, _)| k == "refresh_token"))
        .filter(|&i| is_opaque(&pairs[i].1));
    let misplaced = pairs.iter().enumerate().any(|(i, (k, v))| {
        carries_nonce_shape(k) || (Some(i) != carrier && carries_nonce_shape(v))
    });
    if misplaced {
        return TokenFate::Withhold(TokenRefusal::NonceMisplaced);
    }
    let Ok(text) = std::str::from_utf8(body) else {
        return TokenFate::Withhold(TokenRefusal::NotUtf8);
    };
    if text.bytes().any(|b| b < 0x20) {
        return TokenFate::Withhold(TokenRefusal::ControlByte);
    }
    let request = match GrantRequest::parse(&form) {
        Ok(request) => request,
        Err(why) => return TokenFate::Withhold(why),
    };
    let Some(exit) = exit.filter(|_| carrier.is_some()) else {
        return TokenFate::Reissue {
            body: request.encode(),
            client_id: request.client_id().map(str::to_owned),
            origin: request.grant.unsubstituted_origin(),
            code: (request.grant == RequestedGrant::AuthorizationCode)
                .then(|| request.first("code").map(LoginProof::of_code))
                .flatten(),
        };
    };
    if let Some(rewrite) = request.substitute_refresh(ts, now) {
        return TokenFate::Substitute(rewrite);
    }
    match exit {
        SdkExit::LogsOut => TokenFate::Neutralise(request.emptied()),
        SdkExit::Retries => TokenFate::Withhold(TokenRefusal::UpdateClientUnresolved),
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/ui/token_filter/request/grant.rs"]
mod tests;
