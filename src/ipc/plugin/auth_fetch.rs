use super::{ipc_callback_err, ipc_callback_ok, park_query, take_ipc_callback};
use crate::app_state::{IpcCallback, IpcMessage, PluginCredential, with_state};
use crate::plugins::outbound::{OutboundRequest, PluginFetchError};
use crate::state::{LoadClient, NotAdmitted, PLUGIN_CLIENT, PluginClient, Pool, plugin_client};
use std::sync::LazyLock;
use tokio_util::sync::CancellationToken;

pub(super) fn handle_plugin_fetch(
    msg: &IpcMessage,
    caller: &crate::ipc::caller::Attributed,
    query_id: i64,
    callback: IpcCallback,
) {
    // Taken from the gate's own resolution rather than read off argument 0 or resolved again: the
    // plugin named in a blocked-exfiltration line is the one the gate actually admitted.
    let plugin_id = caller.plugin_id.to_string();
    let url = msg.arg(1).to_string();
    let raw_opts = msg.arg(2);
    let opts_json = if raw_opts.is_empty() { "{}" } else { raw_opts }.to_string();

    // Block non-Tidal requests that carry a real token in URL or opts (body/headers).
    if !crate::plugins::fetch::is_tidal_api(&url) {
        let payload = if opts_json == "{}" {
            None
        } else {
            Some(opts_json.as_str())
        };
        if super::scrub::leaks_real_token(&url, payload) {
            crate::vprintln!(
                "[PLUGIN:FETCH] BLOCKED token exfiltration from '{}' to {}",
                plugin_id,
                crate::util::truncate_str(&crate::util::redact_url_query(&url), 80)
            );
            ipc_callback_err(&callback, 403, "plugin.fetch: request blocked");
            return;
        }
    }

    // The capability travels on for the credential check. Attribution alone cannot make it:
    // a plugin unloading after a logout is still legitimately itself, which is why the
    // capability outlives the unload at all; what it must not still buy is a live token.
    dispatch_authenticated_fetch(
        "plugin.fetch",
        plugin_id,
        url,
        &opts_json,
        query_id,
        callback,
        TokenSource::Capability(caller.capability),
    );
}

/// Authenticated fetch restricted to TIDAL API hosts.
/// Used by core bundle (@luna/lib) - the token never leaves Rust.
pub(super) fn handle_tidal_fetch(msg: &IpcMessage, query_id: i64, callback: IpcCallback) {
    let url = msg.arg(0).to_string();
    let raw_opts = msg.arg(1);
    let opts_json = if raw_opts.is_empty() { "{}" } else { raw_opts }.to_string();

    // Reject non-TIDAL URLs - this channel only serves authenticated TIDAL API requests
    if !crate::plugins::fetch::is_tidal_api(&url) {
        ipc_callback_err(
            &callback,
            403,
            &format!("tidal.fetch rejected: not a TIDAL API URL ({url})"),
        );
        return;
    }

    // Reject while no session holds a token: an unauthenticated request would 403 and be
    // memoized as a failure on the frontend.
    let Some(token) = with_state(|state| state.access_token().map(str::to_owned)).flatten() else {
        ipc_callback_err(&callback, 401, "tidal.fetch: no session holds a token");
        return;
    };

    dispatch_authenticated_fetch(
        "tidal.fetch",
        "@luna/lib".to_string(),
        url,
        &opts_json,
        query_id,
        callback,
        TokenSource::Session(token),
    );
}

/// Where `dispatch_authenticated_fetch` takes the token it attaches.
enum TokenSource<'a> {
    /// `tidal.fetch`, plugins included (through `TidalApi`): its handler checked only the TIDAL
    /// API host and the session's stored token; no capability check.
    Session(String),
    /// `plugin.fetch`: honoured only under the session that minted the capability.
    Capability(&'a str),
}

/// The client a request leaves through, and with it the cookies it carries.
enum Egress {
    /// `tidal.fetch` names no plugin.
    Shared,
    Load(LoadClient),
}

impl Egress {
    async fn client(&self) -> Result<&PluginClient, reqwest::Error> {
        plugin_client(match self {
            Self::Shared => &PLUGIN_CLIENT,
            Self::Load(client) => client,
        })
        .await
    }
}

fn dispatch_authenticated_fetch(
    channel: &'static str,
    plugin_id: String,
    url: String,
    opts_json: &str,
    query_id: i64,
    callback: IpcCallback,
    source: TokenSource,
) {
    // Before the credential and before the callback is parked: a refused request reads no token.
    let request = match OutboundRequest::from_object(&url, opts_json) {
        Ok(request) => request,
        Err(refusal) => {
            crate::vprintln!(
                "[PLUGIN:FETCH] REFUSED '{plugin_id}' to {}: {refusal}",
                crate::util::refused_host(&url)
            );
            ipc_callback_err(
                &callback,
                refusal.status() as i32,
                &format!("{channel} refused: {refusal}"),
            );
            return;
        }
    };
    let pool: &'static Pool = match source {
        TokenSource::Session(_) => &TIDAL_FETCHES,
        TokenSource::Capability(_) => &PLUGIN_FETCHES,
    };
    let (credential, egress) = match source {
        TokenSource::Session(token) => (PluginCredential::Credential(token), Some(Egress::Shared)),
        // The comparison and the credential read share one lock deliberately: a session change
        // landing between them would hand out the very token the comparison exists to refuse.
        // Same shape as the guards at the token mint sites, and for the same reason.
        TokenSource::Capability(cap) => with_state(|state| {
            let credential = PluginCredential::for_plugin(
                state.plugin_manager.capability_epoch(cap),
                state.session_epoch,
                state.token_state.as_ref(),
            );
            (
                credential,
                state.plugin_manager.load_client(cap).map(Egress::Load),
            )
        })
        .unwrap_or((PluginCredential::PastSession, None)),
    };
    let (token, egress) = match (credential, egress) {
        (PluginCredential::Credential(token), Some(egress)) => (token, egress),
        // Sent without a token, as a plugin's request always was outside a session.
        (PluginCredential::NoCredential, Some(egress)) => (String::new(), egress),
        (PluginCredential::PastSession, _) | (_, None) => {
            // A capability minted under a session the user has left. The plugin holding it was
            // injected as that session ended, and nothing tracks it any more. This is the last
            // place that can refuse it the credential.
            crate::vprintln!(
                "[PLUGIN:FETCH] REFUSED '{plugin_id}': capability outlived its session"
            );
            ipc_callback_err(
                &callback,
                403,
                "plugin.fetch: capability belongs to a past session",
            );
            return;
        }
    };
    let Some(cancel) = park_query(query_id, callback) else {
        return;
    };
    crate::state::rt_handle().spawn(async move {
        fetch_and_answer(
            channel, pool, &egress, &plugin_id, request, &token, query_id, &cancel,
        )
        .await;
    });
}

/// How many `plugin.fetch` requests, `proxy.head` included, run at once. The queue clears the
/// largest burst a store plugin sends, 100 in one `Promise.all`.
pub(super) static PLUGIN_FETCHES: LazyLock<Pool> = LazyLock::new(|| Pool::with_queue_cap(8, 128));

/// How many `tidal.fetch` requests run at once, apart from `plugin.fetch`'s permits. Plugins reach
/// it too, with no identity to tell them from the page: this lane is shared, not split. Its queue
/// holds a whole 30 s TIDAL stall at the pace of the page's `RateGate`, 12 starts a second.
static TIDAL_FETCHES: LazyLock<Pool> = LazyLock::new(|| Pool::with_queue_cap(16, 512));

async fn fetch_and_answer(
    channel: &'static str,
    pool: &'static Pool,
    egress: &Egress,
    plugin_id: &str,
    request: OutboundRequest,
    token: &str,
    query_id: i64,
    cancel: &CancellationToken,
) {
    // Held until the answer is handed over: the reply's copies count against the pool too.
    let _permit = match pool.admit_unless(cancel).await {
        Ok(permit) => permit,
        // The page left while this waited: nothing was sent, and its callback is already gone.
        Err(NotAdmitted::Cancelled) => return,
        Err(NotAdmitted::Full(full)) => {
            if let Some(cb) = take_ipc_callback(query_id) {
                ipc_callback_err(&cb, 503, &format!("{channel} refused: {full}"));
            }
            return;
        }
    };
    // Some for the page's `tidal.fetch`: the url the connection watch asks about when it fails.
    let own = matches!(egress, Egress::Shared).then(|| request.url().as_str().to_string());
    let result = match egress.client().await {
        Ok(client) => crate::plugins::fetch::plugin_fetch(client, plugin_id, request, token).await,
        Err(e) => Err(PluginFetchError::of_send(e)),
    };
    let Some(cb) = take_ipc_callback(query_id) else {
        return;
    };
    // Defence-in-depth: scrub any leaked real token before plugin JS sees it.
    let json = result.and_then(|mut reply| {
        super::scrub::scrub_reply(&mut reply);
        reply.into_json()
    });
    match json {
        Ok(json) => ipc_callback_ok(&cb, &json),
        Err(e) => {
            // Never gated: a legitimate plugin cut by the cap leaves a trace.
            if let PluginFetchError::TooLarge(_) = e {
                crate::verr!("[PLUGIN:FETCH] '{plugin_id}' reply {e}");
            }
            let status = failure_status(&e, own.is_some());
            if let Some(url) = own
                && status == 504
            {
                crate::audio::outage::suspect(&url, false);
            }
            ipc_callback_err(&cb, status, &format!("{channel} {e}"))
        }
    }
}

/// The status a failed fetch is answered with. `own` is a `tidal.fetch`, which gets 504 whenever
/// no answer came. A `plugin.fetch` tells a timeout from a failed send.
fn failure_status(e: &PluginFetchError, own: bool) -> i32 {
    match e {
        PluginFetchError::Refused(_) => 403,
        PluginFetchError::TooLarge(_) => 502,
        PluginFetchError::TimedOut => 504,
        PluginFetchError::Transport(_) | PluginFetchError::Body(_) if own => 504,
        PluginFetchError::Transport(_) | PluginFetchError::Body(_) => 500,
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ipc/auth_fetch.rs"]
mod tests;
