//! TIDAL's tokens, the user's and the app's: which answer replaces them, and which one a plugin's
//! request or a cast may carry.

use super::{AppState, EndedSession};
use crate::platform::secure_store::ClientBinding;
use crate::ui::nav::LoginProof;

/// One token exchange or refresh, for [`AppState::commit_token_generation`].
pub(crate) struct TokenGrant<'a> {
    pub(crate) access_token: &'a str,
    pub(crate) refresh_token: Option<&'a str>,
    pub(crate) opaque_at: &'a str,
    /// The nonce minted for `refresh_token`. `None` without one, and on a take in place, which
    /// mints no nonce and reads none.
    pub(crate) opaque_rt: Option<&'a str>,
    pub(crate) expires_in: Option<u64>,
    pub(crate) user_id: Option<&'a str>,
    pub(crate) granted_scopes: &'a [String],
    /// The client_id the exchange was sent with, when one was observed.
    pub(crate) client_id: Option<&'a str>,
}

/// What a token answer is, read on its shape and never on the request: a request body names its
/// grant, and a plugin writes request bodies.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum GrantKind {
    /// A new refresh token: a sign-in, or a refresh that rotated it.
    Login,
    /// An access token for a user, the refresh token kept.
    Refresh,
    /// An access token for no user: the app-level `client_credentials` grant.
    Application,
}

impl GrantKind {
    pub(crate) fn of(refresh_token: bool, user_id: bool) -> Self {
        match (refresh_token, user_id) {
            (true, _) => Self::Login,
            (false, true) => Self::Refresh,
            (false, false) => Self::Application,
        }
    }
}

/// What the refresh Rust sends at boot owes the session it restored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) enum RefreshDuty {
    /// Nothing restored, or the refresh already ran.
    #[default]
    Spent,
    /// The page holds this session's nonces: prove the refresh token alive, and update the
    /// generation in place so the page's nonces keep naming it.
    Check,
    /// The page holds real tokens: the answer becomes a new generation of nonces.
    CheckAndRotate,
}

/// How a user generation is committed: a sign-in may replace the account, a refresh never does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UserCommit {
    Login,
    Refresh,
}

/// The app-level token, apart from the user's generation.
pub(crate) struct AppToken {
    /// Handed to the page and kept across renewals: the page's copy never goes stale.
    pub(crate) opaque_at: String,
    pub(crate) access_token: String,
}

/// How a token commit ended, for each caller to answer and log in its own terms.
pub(crate) enum TokenCommit {
    /// The session the exchange was issued under has ended: nothing was written.
    Refused,
    /// A refresh answered for another account than the current one: nothing was written.
    SwappedAccount,
    /// The grant is the current generation; `durable` says whether it belongs on disk. `ended` is
    /// the session a sign-in to another account closed, for the caller to settle off the lock.
    Committed {
        durable: bool,
        ended: Option<EndedSession>,
    },
}

/// What a plugin's request to TIDAL may carry. Read from the stored token only: no page script
/// can hand Rust the token a plugin's request is sent with.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PluginCredential {
    Credential(String),
    /// No session holds a token: the request goes without one.
    NoCredential,
    /// The capability was issued to a session the user has left, or to none.
    PastSession,
}

impl PluginCredential {
    /// The session check comes first: a stale capability is refused whether or not a token exists.
    pub(crate) fn for_plugin(
        capability_epoch: Option<u64>,
        session_epoch: u64,
        token_state: Option<&crate::platform::secure_store::StoredTokenState>,
    ) -> Self {
        if capability_epoch != Some(session_epoch) {
            return Self::PastSession;
        }
        match live_access_token(token_state) {
            Some(token) => Self::Credential(token.to_string()),
            None => Self::NoCredential,
        }
    }
}

/// No expiry rule: TIDAL answers an expired token with a 401 the caller can act on.
fn live_access_token(
    token_state: Option<&crate::platform::secure_store::StoredTokenState>,
) -> Option<&str> {
    token_state
        .map(|ts| ts.current.access_token.as_str())
        .filter(|token| !token.is_empty())
}

/// The current generation takes an answer's access token without changing its nonces; the ones
/// the page holds keep naming it. A rotated refresh token goes to `previous` too when both share a
/// refresh nonce: two generations naming one nonce hold one token. The client is the caller's.
fn take_in_place(
    current: &mut crate::platform::secure_store::TokenGeneration,
    previous: Option<&mut crate::platform::secure_store::TokenGeneration>,
    grant: &TokenGrant,
) {
    current.access_token = grant.access_token.to_owned();
    current.access_expires = crate::util::now_unix_secs() + grant.expires_in.unwrap_or(3600);
    current.version += 1;
    if current.user_id.is_none() {
        current.user_id = grant.user_id.map(str::to_owned);
    }
    if !grant.granted_scopes.is_empty() {
        current.granted_scopes = grant.granted_scopes.to_vec();
    }
    if let Some(rotated) = grant.refresh_token.filter(|rt| !rt.is_empty()) {
        if let Some(prev) = previous
            && prev.opaque_rt == current.opaque_rt
        {
            prev.refresh_token = rotated.to_owned();
        }
        current.refresh_token = rotated.to_owned();
    }
}

impl AppState {
    /// Makes `grant` the current token generation and keeps the one it replaces for 30 seconds.
    ///
    /// A refresh for another account than the current one writes nothing: committed, it would
    /// switch the SDK to that account. A sign-in to another account ends the current session first,
    /// in this same section. The new generation inherits nothing of the departed one.
    pub(crate) fn apply_token_generation(
        &mut self,
        session_epoch: u64,
        grant: &TokenGrant,
        rule: UserCommit,
    ) -> TokenCommit {
        // The session that issued the exchange may have ended while it was on the wire.
        // Committing then would re-authenticate the live process as the departed account. The
        // bump and this read are critical sections of the one `AppState` mutex, which orders them.
        if self.session_epoch != session_epoch {
            return TokenCommit::Refused;
        }
        let current_user = self
            .token_state
            .as_ref()
            .and_then(|ts| ts.current.user_id.as_deref());
        let other_account =
            matches!((current_user, grant.user_id), (Some(was), Some(is)) if was != is);
        let ended = match (rule, other_account) {
            (UserCommit::Refresh, true) => return TokenCommit::SwappedAccount,
            (UserCommit::Login, true) => Some(self.end_session()),
            (_, false) => None,
        };
        let now_secs = crate::util::now_unix_secs();

        let (real_rt, ort) = if let Some(rt) = grant.refresh_token {
            (
                rt.to_string(),
                grant.opaque_rt.unwrap_or_default().to_string(),
            )
        } else if let Some(ref ts) = self.token_state {
            (
                ts.current.refresh_token.clone(),
                ts.current.opaque_rt.clone(),
            )
        } else {
            (String::new(), String::new())
        };

        let prior_client = self.token_state.as_ref().map(|ts| &ts.current.client);
        let client = match rule {
            UserCommit::Login => ClientBinding::after_login(prior_client, grant.client_id),
            UserCommit::Refresh => ClientBinding::after_refresh(prior_client, grant.client_id),
        };
        let new_gen = crate::platform::secure_store::TokenGeneration {
            access_token: grant.access_token.to_string(),
            refresh_token: real_rt,
            opaque_at: grant.opaque_at.to_string(),
            opaque_rt: ort,
            version: self
                .token_state
                .as_ref()
                .map(|ts| ts.current.version + 1)
                .unwrap_or(1),
            access_expires: now_secs + grant.expires_in.unwrap_or(3600),
            user_id: grant.user_id.map(str::to_owned),
            granted_scopes: grant.granted_scopes.to_vec(),
            client,
        };
        let durable = new_gen.is_durable();

        let previous = self.token_state.as_ref().map(|ts| ts.current.clone());
        self.token_state = Some(crate::platform::secure_store::StoredTokenState {
            current: new_gen,
            previous,
            previous_valid_until: Some(now_secs + 30),
        });

        TokenCommit::Committed { durable, ended }
    }

    /// [`Self::apply_token_generation`], then the new generation queued to disk when durable.
    pub(crate) fn commit_token_generation(
        &mut self,
        session_epoch: u64,
        grant: &TokenGrant,
        rule: UserCommit,
    ) -> TokenCommit {
        let commit = self.apply_token_generation(session_epoch, grant, rule);
        if let TokenCommit::Committed { durable, .. } = &commit {
            let data_dir = crate::state::cache_data_dir();
            // Only a durable generation belongs on disk. One without a refresh token would
            // replace a credential that still works, and the next launch would restore a session
            // whose refresh token is empty.
            if let (true, Some(ts)) = (*durable, &self.token_state) {
                crate::platform::secure_store::save_queued(&data_dir, ts);
            }
        }
        commit
    }

    /// [`Self::apply_refresh_in_place`], then the generation queued to disk in the same section.
    pub(crate) fn refresh_in_place(
        &mut self,
        session_epoch: u64,
        version_sent: u64,
        refresh_token_sent: &str,
        grant: &TokenGrant,
    ) -> bool {
        let applied =
            self.apply_refresh_in_place(session_epoch, version_sent, refresh_token_sent, grant);
        if applied && let Some(ts) = &self.token_state {
            crate::platform::secure_store::save_queued(&crate::state::cache_data_dir(), ts);
        }
        applied
    }

    /// A refresh Rust sent got its answer: the current generation takes the new access token in
    /// place (see `take_in_place`); a new nonce would leave the page sending the replaced one.
    ///
    /// Refused unless the generation is still the one the request was sent for (same session,
    /// version and refresh token) and the answer is for its user. The answer proves the client it
    /// was sent with.
    pub(crate) fn apply_refresh_in_place(
        &mut self,
        session_epoch: u64,
        version_sent: u64,
        refresh_token_sent: &str,
        grant: &TokenGrant,
    ) -> bool {
        if self.session_epoch != session_epoch {
            return false;
        }
        let Some(crate::platform::secure_store::StoredTokenState {
            current, previous, ..
        }) = self.token_state.as_mut()
        else {
            return false;
        };
        let same_user = match (current.user_id.as_deref(), grant.user_id) {
            (Some(was), Some(is)) => was == is,
            _ => true,
        };
        if current.version != version_sent
            || current.refresh_token.is_empty()
            || current.refresh_token != refresh_token_sent
            || !same_user
        {
            return false;
        }
        take_in_place(current, previous.as_mut(), grant);
        current.client = ClientBinding::after_refresh(Some(&current.client), grant.client_id);
        true
    }

    /// A web-session exchange the page sent while Rust held its session: the current generation
    /// takes the answer in place, as a boot refresh does, and its nonces are what the page gets
    /// back. Only for the generation's own user, a missing one included: an answer for anyone else
    /// would sign the page in as them. `None` writes nothing.
    pub(crate) fn adopt_web_session(
        &mut self,
        session_epoch: u64,
        grant: &TokenGrant,
    ) -> Option<(String, String)> {
        if self.session_epoch != session_epoch {
            return None;
        }
        let crate::platform::secure_store::StoredTokenState {
            current, previous, ..
        } = self.token_state.as_mut()?;
        if current.user_id.is_none() || current.user_id.as_deref() != grant.user_id {
            return None;
        }
        take_in_place(current, previous.as_mut(), grant);
        current.client = ClientBinding::after_web_session(&current.client);
        Some((current.opaque_at.clone(), current.opaque_rt.clone()))
    }

    /// [`Self::adopt_web_session`], then the generation queued to disk in the same section.
    pub(crate) fn commit_web_session(
        &mut self,
        session_epoch: u64,
        grant: &TokenGrant,
    ) -> Option<(String, String)> {
        let adopted = self.adopt_web_session(session_epoch, grant)?;
        if let Some(ts) = &self.token_state {
            crate::platform::secure_store::save_queued(&crate::state::cache_data_dir(), ts);
        }
        Some(adopted)
    }

    /// The token endpoint refused the refresh token Rust sent as dead: the session ends, provided
    /// it is still the one that token belonged to. A login or another refresh in between keeps it.
    pub(crate) fn end_dead_session(
        &mut self,
        session_epoch: u64,
        refresh_token_sent: &str,
    ) -> Option<EndedSession> {
        let still_that_session = self.session_epoch == session_epoch
            && self.token_state.as_ref().is_some_and(|ts| {
                !ts.current.refresh_token.is_empty()
                    && ts.current.refresh_token == refresh_token_sent
            });
        still_that_session.then(|| self.end_session())
    }

    /// Stores an app-level token and returns the nonce the page gets for it: the existing one when
    /// a token is already held, renewed in place. No session guard: it names no user, and the
    /// user's generation and the disk are never touched.
    pub(crate) fn apply_app_token(&mut self, grant: &TokenGrant) -> String {
        match &mut self.app_token {
            Some(held) => {
                held.access_token = grant.access_token.to_owned();
                held.opaque_at.clone()
            }
            None => {
                self.app_token = Some(AppToken {
                    opaque_at: grant.opaque_at.to_owned(),
                    access_token: grant.access_token.to_owned(),
                });
                grant.opaque_at.to_owned()
            }
        }
    }

    /// The last sign-in return the main frame received; a newer one replaces it.
    pub(crate) fn record_login_proof(&mut self, proof: LoginProof) {
        self.login_proof = Some(proof);
    }

    /// Whether a code exchange carried the code of the sign-in return held: no code, or no return,
    /// proves nothing.
    pub(crate) fn proves_login(&self, code: Option<LoginProof>) -> bool {
        code.is_some() && self.login_proof == code
    }

    /// A committed sign-in spends its return: the same code never commits twice.
    pub(crate) fn spend_login_proof(&mut self) {
        self.login_proof = None;
    }

    /// The access token of the session in progress, for a request made on its behalf.
    pub(crate) fn access_token(&self) -> Option<&str> {
        live_access_token(self.token_state.as_ref())
    }

    /// The access token a cast may borrow: none once the page reported no user, though Rust keeps
    /// the credential.
    pub(crate) fn lendable_access_token(&self) -> Option<&str> {
        self.access_token().filter(|_| self.session_for_plugins())
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app_state/tokens.rs"]
mod tests;
