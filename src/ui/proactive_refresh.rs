//! Rust's own refresh of the session it holds. At boot it proves the refresh token alive and
//! moves the store to a new generation when the page's blob held real tokens: web.loaded starts it
//! while a `RefreshDuty` is owed. A cast renews a lapsed access token in place.

use cef::{ImplBrowser, ImplFrame};

use crate::app_state::RefreshDuty;

pub(crate) fn trigger_if_needed() {
    let duty = crate::app_state::with_state(|state| std::mem::take(&mut state.refresh_duty))
        .unwrap_or_default();
    if duty == RefreshDuty::Spent {
        return;
    }

    let Some(sent) = crate::app_state::with_state(|state| SentRefresh::of(state)).flatten() else {
        return;
    };

    crate::vprintln!("[AUTH]   Proactive refresh: starting ({duty:?})");
    crate::state::rt_handle().spawn(do_refresh(sent, duty));
}

/// What the token endpoint said of a refresh token Rust sent. Read on the status and `error`
/// alone, never on `error_description`. Only a request Rust sent reaches here: the page's own
/// answers never decide that a session is dead.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum RefreshVerdict {
    /// A 200 carrying an access token, read once here.
    Fresh(RefreshedTokens),
    /// `400 invalid_grant`: the refresh token is dead.
    Dead,
    /// `401 invalid_client`: the token lives but not with that client. Nothing is touched: the
    /// stored client stays unproven and the page's next refresh sends its own.
    ClientRefused,
    /// Anything else: network, timeout, 5xx, another 4xx, a body that is not JSON.
    Inconclusive,
}

impl RefreshVerdict {
    pub(crate) fn classify(status: u16, body: &str) -> Self {
        let json = serde_json::from_str::<serde_json::Value>(body).ok();
        let field = |key: &str| {
            json.as_ref()
                .and_then(|j| j.get(key)?.as_str())
                .unwrap_or("")
        };
        match (status, field("error")) {
            (200, _) => json
                .as_ref()
                .and_then(RefreshedTokens::read)
                .map_or(Self::Inconclusive, Self::Fresh),
            (400, "invalid_grant") => Self::Dead,
            (401, "invalid_client") => Self::ClientRefused,
            _ => Self::Inconclusive,
        }
    }
}

/// What a 200 to a refresh carried. It holds live credentials: its `Debug` never prints them.
#[derive(Clone, PartialEq, Eq)]
pub(crate) struct RefreshedTokens {
    access_token: String,
    refresh_token: Option<String>,
    expires_in: Option<u64>,
    user_id: Option<String>,
    granted_scopes: Vec<String>,
}

impl RefreshedTokens {
    /// `None` unless the answer carries an access token that is not empty.
    fn read(json: &serde_json::Value) -> Option<Self> {
        let field = |key: &str| json.get(key).and_then(|v| v.as_str()).map(str::to_owned);
        Some(Self {
            access_token: field("access_token").filter(|at| !at.is_empty())?,
            refresh_token: field("refresh_token"),
            expires_in: json.get("expires_in").and_then(|v| v.as_u64()),
            user_id: json
                .get("user_id")
                .and_then(|v| v.as_u64())
                .map(|v| v.to_string()),
            granted_scopes: field("scope")
                .map(|s| s.split(' ').map(str::to_owned).collect())
                .unwrap_or_default(),
        })
    }
}

impl std::fmt::Debug for RefreshedTokens {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RefreshedTokens")
            .field("expires_in", &self.expires_in)
            .field("user_id", &self.user_id)
            .field("granted_scopes", &self.granted_scopes)
            .finish_non_exhaustive()
    }
}

/// The refresh Rust sends, and the generation it was read from.
struct SentRefresh {
    refresh_token: String,
    client_id: String,
    scope: String,
    session_epoch: u64,
    version: u64,
}

/// Bounds a token endpoint that accepts the connection and never answers.
const REFRESH_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(30);

impl SentRefresh {
    /// `None` without a session holding a refresh token. The epoch is read with the credential and
    /// carried through the round trip: it names the session the answer is for.
    fn of(state: &crate::app_state::AppState) -> Option<Self> {
        let ts = state.token_state.as_ref()?;
        (!ts.current.refresh_token.is_empty()).then(|| Self {
            refresh_token: ts.current.refresh_token.clone(),
            client_id: ts.current.client.id().to_owned(),
            scope: ts.current.granted_scopes.join(" "),
            session_epoch: state.session_epoch,
            version: ts.current.version,
        })
    }

    /// Sends the refresh and logs what went wrong. No AppState lock is held.
    async fn ask(&self) -> RefreshVerdict {
        if self.client_id.is_empty() {
            // The token endpoint rejects a refresh grant with no client_id (400, sub_status 1002):
            // a request here can only fail. The page's SDK refreshes the session itself.
            crate::vprintln!("[AUTH]   Refresh: no client_id, skipped");
            return RefreshVerdict::Inconclusive;
        }

        let client = &*crate::state::AUTH_CLIENT;

        let mut body = format!(
            "grant_type=refresh_token&refresh_token={}&client_id={}",
            url::form_urlencoded::byte_serialize(self.refresh_token.as_bytes()).collect::<String>(),
            url::form_urlencoded::byte_serialize(self.client_id.as_bytes()).collect::<String>(),
        );
        if !self.scope.is_empty() {
            body.push_str("&scope=");
            body.push_str(
                &url::form_urlencoded::byte_serialize(self.scope.as_bytes()).collect::<String>(),
            );
        }

        let url = format!(
            "https://{}{}",
            crate::ui::nav::HOST_AUTH,
            crate::ui::nav::PATH_OAUTH_TOKEN
        );

        let resp = match client
            .post(&url)
            .header("Content-Type", "application/x-www-form-urlencoded")
            .body(body)
            .timeout(REFRESH_TIMEOUT)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                let e = anyhow::Error::new(e.without_url());
                crate::verr!("[AUTH]   Refresh failed: {e:#}");
                return RefreshVerdict::Inconclusive;
            }
        };

        let status = resp.status().as_u16();
        let resp_body = match resp.text().await {
            Ok(body) => body,
            Err(e) => {
                let e = anyhow::Error::new(e.without_url());
                crate::verr!("[AUTH]   Refresh: {status}, body not read: {e:#}");
                return RefreshVerdict::Inconclusive;
            }
        };

        let verdict = RefreshVerdict::classify(status, &resp_body);
        match &verdict {
            // The line counts how often a store holds a stale client.
            RefreshVerdict::ClientRefused => {
                crate::verr!("[AUTH] Refresh: the stored client was refused for its token");
            }
            RefreshVerdict::Inconclusive => {
                crate::vprintln!(
                    "[AUTH]   Refresh: {} {}",
                    status,
                    crate::util::truncate_str(&resp_body, 200)
                );
            }
            RefreshVerdict::Fresh(_) | RefreshVerdict::Dead => {}
        }
        verdict
    }

    fn grant<'a>(
        &'a self,
        tokens: &'a RefreshedTokens,
        opaque_at: &'a str,
        opaque_rt: Option<&'a str>,
    ) -> crate::app_state::TokenGrant<'a> {
        crate::app_state::TokenGrant {
            access_token: &tokens.access_token,
            refresh_token: tokens.refresh_token.as_deref(),
            opaque_at,
            opaque_rt,
            expires_in: tokens.expires_in,
            user_id: tokens.user_id.as_deref(),
            granted_scopes: &tokens.granted_scopes,
            client_id: Some(&self.client_id),
        }
    }
}

/// Renews a lapsed access token in place. A dead or refused refresh token is left to the page and
/// to the next boot: a cast ends no session.
pub(crate) async fn renew_lapsed_access_token() {
    // A minute early, as TIDAL's SDK counts an expiry.
    let due = crate::util::now_unix_secs().saturating_add(60);
    let Some(sent) = crate::app_state::with_state(|state| {
        let expires = state.token_state.as_ref()?.current.access_expires;
        (expires <= due).then(|| SentRefresh::of(state)).flatten()
    })
    .flatten() else {
        return;
    };
    match sent.ask().await {
        RefreshVerdict::Fresh(tokens) => {
            let grant = sent.grant(&tokens, "", None);
            let applied = crate::app_state::with_state(|state| {
                state.refresh_in_place(
                    sent.session_epoch,
                    sent.version,
                    &sent.refresh_token,
                    &grant,
                )
            });
            if applied == Some(true) {
                crate::vprintln!("[AUTH]   Lapsed access token renewed for a cast");
            } else {
                crate::vprintln!("[AUTH]   Refresh answered for a session since replaced, dropped");
            }
        }
        RefreshVerdict::Dead => {
            crate::verr!("[AUTH] this PC's refresh token is refused as dead: sign in again")
        }
        RefreshVerdict::ClientRefused | RefreshVerdict::Inconclusive => {
            crate::verr!("[AUTH] this PC's lapsed access token could not be renewed")
        }
    }
}

async fn do_refresh(sent: SentRefresh, duty: RefreshDuty) {
    let tokens = match sent.ask().await {
        RefreshVerdict::Fresh(tokens) => tokens,
        RefreshVerdict::Dead => {
            end_dead_session(&sent);
            return;
        }
        RefreshVerdict::ClientRefused | RefreshVerdict::Inconclusive => return,
    };

    // An update in place keeps the nonces the page holds: none is minted for it. A rotation mints
    // them off the AppState lock, and skips this cycle on RNG failure.
    let (opaque_at, opaque_rt_new) = match duty {
        RefreshDuty::CheckAndRotate => {
            let Some(opaque_at) = crate::ui::token_filter::generate_opaque() else {
                return;
            };
            let opaque_rt = match tokens.refresh_token {
                Some(_) => match crate::ui::token_filter::generate_opaque() {
                    Some(o) => Some(o),
                    None => return,
                },
                None => None,
            };
            (opaque_at, opaque_rt)
        }
        RefreshDuty::Check | RefreshDuty::Spent => (String::new(), None),
    };

    let grant = sent.grant(&tokens, &opaque_at, opaque_rt_new.as_deref());
    // The check lives INSIDE the closure, atomic with the writes it guards; `committed` carries its
    // answer out.
    let committed = crate::app_state::with_state(|state| match duty {
        RefreshDuty::Check => {
            let applied = state.refresh_in_place(
                sent.session_epoch,
                sent.version,
                &sent.refresh_token,
                &grant,
            );
            if !applied {
                crate::vprintln!(
                    "[AUTH]   Refresh answered for a generation already replaced, dropped"
                );
            }
            applied
        }
        RefreshDuty::CheckAndRotate => match state.commit_token_generation(
            sent.session_epoch,
            &grant,
            crate::app_state::UserCommit::Refresh,
        ) {
            crate::app_state::TokenCommit::Refused => {
                crate::vprintln!("[AUTH]   Refresh answered for a session already left, dropped");
                false
            }
            crate::app_state::TokenCommit::SwappedAccount => {
                crate::verr!("[AUTH] Proactive refresh answered for another account, dropped");
                false
            }
            crate::app_state::TokenCommit::Committed { durable, .. } => {
                if !durable {
                    crate::vprintln!(
                        "[AUTH]   Refresh landed with no refresh token - stored credential kept"
                    );
                }
                true
            }
        },
        RefreshDuty::Spent => false,
    })
    .unwrap_or(false);

    if !committed {
        return;
    }
    crate::vprintln!(
        "[AUTH]   Proactive refresh complete ({} chars)",
        tokens.access_token.len()
    );
}

/// The stored refresh token is dead: the session ends and the store is erased, then the page
/// reloads onto the sign-in screen with its credential blob purged before the SDK starts. Armed
/// by the boot refresh alone (at most once per process).
fn end_dead_session(sent: &SentRefresh) {
    let ended = crate::app_state::with_state(|state| {
        let ended = state.end_dead_session(sent.session_epoch, &sent.refresh_token)?;
        crate::platform::secure_store::delete_queued(&crate::state::cache_data_dir());
        Some(ended)
    })
    .flatten();
    let Some(ended) = ended else {
        crate::vprintln!("[AUTH]   Dead refresh token answered for a session already left");
        return;
    };
    crate::verr!("[AUTH] Proactive refresh: the stored refresh token is dead, session ended");
    crate::ipc::plugin::settle_ended_session(&ended);
    crate::ui::NEEDS_BOOT_BLOB_PURGE.store(true, std::sync::atomic::Ordering::Release);
    reload_desktop_page();
}

/// Reloads the main frame when it is TIDAL's desktop page; any other page takes the purge on the
/// next desktop page load.
fn reload_desktop_page() {
    let Some(Some(browser)) = crate::app_state::with_state(|state| state.browser.clone()) else {
        return;
    };
    let on_desktop = browser.main_frame().is_some_and(|frame| {
        let url = crate::ui::token_filter::userfree_to_string(&frame.url());
        crate::ui::nav::PageKind::classify(&url) == crate::ui::nav::PageKind::DesktopApp
    });
    if on_desktop {
        browser.reload();
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ui/proactive_refresh.rs"]
mod tests;
