//! Plugin-store fetch proxy.
//!
//! The plugin store fetches each `store.json` from a GitHub `releases/download` URL. GitHub
//! 302-redirects to a signed `release-assets.githubusercontent.com` CDN URL, and Chromium's
//! network stack rejects that redirect target with `net::ERR_INVALID_ARGUMENT` (an unguarded,
//! unconfigurable header-safety check). reqwest follows the same redirect fine; we take the
//! request over with a `ResourceHandler` and serve the bytes ourselves, transparent to the
//! renderer. Non-GitHub store hosts keep going through CEF natively.

use std::sync::{Arc, LazyLock, Mutex};
use std::time::Duration;

use cef::*;
use tokio_util::sync::CancellationToken;

use crate::state::Pool;
use crate::ui::hosts::{HostVerdict, PermittedUrl};
use crate::ui::token_filter::userfree_to_string;

/// Overall budget for a single store fetch (connect + redirect + body).
const STORE_FETCH_TIMEOUT_SECS: u64 = 15;
/// Body cap: a `store.json` is a few KB; this only bounds a hostile/oversized source.
const MAX_STORE_BYTES: usize = 16 * 1024 * 1024;

/// True for a `store.json` fetch on any host but a TIDAL sign-in or malformed one, which keeps
/// Chromium's own path. Otherwise the safety gate is the JSON validation in `fetch_store`, not an
/// allow-list.
fn should_proxy(url: &str) -> bool {
    url.ends_with("/store.json")
        && url::Url::parse(url).is_ok_and(|parsed| {
            matches!(parsed.scheme(), "https" | "http")
                && HostVerdict::of(&parsed) == HostVerdict::Open
        })
}

/// The store-proxy request handler for a matching GitHub store sub-resource fetch, else None.
/// Wired into BOTH dispatches: the browser-level one (`client/request.rs`) and the context-level
/// one (`csp_filter.rs`). TIDAL's service worker routes some fetches browser-less, and those
/// reach only the context handler.
pub(super) fn intercept(
    url: &str,
    is_navigation: ::std::os::raw::c_int,
    is_download: ::std::os::raw::c_int,
) -> Option<ResourceRequestHandler> {
    if is_navigation == 0 && is_download == 0 && should_proxy(url) {
        crate::vprintln3!("[STORE]  intercept {}", crate::util::truncate_str(url, 90));
        Some(StoreProxyRequestHandler::new())
    } else {
        None
    }
}

/// Shared state: a spawned fetch task fills `body`/`status`, then the CEF IO-thread callbacks
/// (`response_headers`, `read`) drain it. The fetch runs off-thread and `cancel` may race it,
/// hence the `Mutex`.
#[derive(Default)]
struct ProxyState {
    body: Vec<u8>,
    offset: usize,
    /// HTTP status to report; 0 means the fetch failed entirely -> reported as 502.
    status: i32,
    /// Set when CEF calls `cancel`; the deferred `cont()` checks it (on the IO thread) and
    /// never resumes a request CEF already aborted.
    cancelled: bool,
    /// Fired by `cancel`: a fetch the page gave up on stops and gives back its pool permit.
    abandoned: CancellationToken,
}

/// Fetch `url` via reqwest (following redirects, size/time capped) and return the body ONLY
/// if it is a conforming store manifest: a JSON object carrying a `plugins` array. `None`
/// on any failure (transport, timeout, oversized) or if the response is not a store manifest
/// (an HTML error page, a binary, a `.exe`, or unrelated JSON). Any link is allowed; this
/// content check is the only gate; only real store data is served, and nothing is executed.
async fn fetch_store(url: &str) -> Option<Vec<u8>> {
    let permitted = PermittedUrl::new(url::Url::parse(url).ok()?).ok()?;
    // Before the timeout: a store waiting behind others still gets its whole budget.
    let _permit = STORE_FETCHES.admit().await.ok()?;
    let body = tokio::time::timeout(Duration::from_secs(STORE_FETCH_TIMEOUT_SECS), async {
        let client = crate::state::plugin_client(&crate::state::PLUGIN_CLIENT)
            .await
            .ok()?;
        let resp = client.get(permitted).await.ok()?;
        resp.body(MAX_STORE_BYTES).await.ok()
    })
    .await
    .ok()
    .flatten()?;

    is_store_manifest(&body).then_some(body)
}

/// How many stores load at once: six, the page's own `MAX_CONCURRENT_STORE_FETCHES` (a page that
/// keeps to it never queues here). Kept apart from the permits of `plugin.fetch`, which a
/// plugin can hold; 64 waiting still takes every default store at once.
static STORE_FETCHES: LazyLock<Pool> = LazyLock::new(|| Pool::with_queue_cap(6, 64));

/// A JSON object carrying a `plugins` array, judged without building the tree the byte cap does
/// not bound.
fn is_store_manifest(body: &[u8]) -> bool {
    crate::util::json::top_level_is_array(body, "plugins").unwrap_or(false)
}

// Hands back the body-serving `StoreProxyHandler` for a matched store request.
wrap_resource_request_handler! {
    pub(super) struct StoreProxyRequestHandler;

    impl ResourceRequestHandler {
        // The trait default returns RV_CANCEL, which kills the request before
        // `resource_handler` can run; we must explicitly continue.
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            ReturnValue::CONTINUE
        }

        fn resource_handler(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            _request: Option<&mut Request>,
        ) -> Option<ResourceHandler> {
            Some(StoreProxyHandler::new(Arc::new(Mutex::new(ProxyState::default()))))
        }
    }
}

// Serves the reqwest-fetched body, bypassing Chromium's network stack.
wrap_resource_handler! {
    pub(super) struct StoreProxyHandler {
        state: Arc<Mutex<ProxyState>>,
    }

    impl ResourceHandler {
        fn open(
            &self,
            request: Option<&mut Request>,
            handle_request: Option<&mut ::std::os::raw::c_int>,
            callback: Option<&mut Callback>,
        ) -> ::std::os::raw::c_int {
            let url = request
                .as_ref()
                .map(|r| userfree_to_string(&r.url()))
                .unwrap_or_default();
            // Async path: return now and finish via `callback` once the fetch resolves: this
            // CEF IO thread is never parked on the (up to 15s) fetch. Resource-handler callbacks
            // are sequenced on a shared CEF thread, and blocking here stalls all resource loads.
            if let Some(hr) = handle_request {
                *hr = 0;
            }
            let Some(callback) = callback else {
                return 0;
            };
            let callback = callback.clone(); // refcounted: stays alive across the await + hand-off
            let state = self.state.clone();
            let abandoned = state.lock().unwrap_or_else(|e| e.into_inner()).abandoned.clone();
            crate::state::rt_handle().spawn(async move {
                let body = tokio::select! {
                    biased;
                    // CEF already aborted the request: nothing to serve, nobody to resume.
                    _ = abandoned.cancelled() => return,
                    body = fetch_store(&url) => body,
                };
                match &body {
                    Some(b) => crate::vprintln!(
                        "[STORE]  served {} ({} bytes)",
                        crate::util::truncate_str(&url, 90),
                        b.len()
                    ),
                    None => crate::vprintln!(
                        "[STORE]  rejected {} (fetch failed or not JSON)",
                        crate::util::truncate_str(&url, 90)
                    ),
                }
                {
                    let mut st = state.lock().unwrap_or_else(|e| e.into_inner());
                    match body {
                        Some(b) => {
                            st.status = 200;
                            st.body = b;
                        }
                        None => st.status = 0,
                    }
                }
                // Resume CEF on its IO thread, where `cancel()` also runs: the `cancelled`
                // check before `cont()` cannot race a cancel. Runs exactly once. The request
                // never hangs.
                let mut task = StoreContinueTask::new(callback, state);
                post_task(ThreadId::IO, Some(&mut task));
            });
            1
        }

        fn response_headers(
            &self,
            response: Option<&mut Response>,
            response_length: Option<&mut i64>,
            _redirect_url: Option<&mut CefString>,
        ) {
            let st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let Some(resp) = response else {
                return;
            };
            // status 0 == reqwest failed outright -> 502, which shows the store UI `response.ok`
            // false instead of hanging. Do NOT touch `redirect_url` (that re-enters the
            // failing Chromium path).
            let status = if st.status == 0 { 502 } else { st.status };
            resp.set_status(status);
            resp.set_mime_type(Some(&CefString::from("application/json")));
            // Chromium still enforces CORS on this served cross-origin response (the
            // store fetches GitHub from the desktop.tidal.com origin); allow it. A simple
            // GET needs no preflight: this single header is enough.
            resp.set_header_by_name(
                Some(&CefString::from("Access-Control-Allow-Origin")),
                Some(&CefString::from("*")),
                1,
            );
            if let Some(len) = response_length {
                *len = st.body.len() as i64;
            }
        }

        fn read(
            &self,
            data_out: *mut u8,
            bytes_to_read: ::std::os::raw::c_int,
            bytes_read: Option<&mut ::std::os::raw::c_int>,
            _callback: Option<&mut ResourceReadCallback>,
        ) -> ::std::os::raw::c_int {
            let Some(br) = bytes_read else {
                return 0;
            };
            if bytes_to_read <= 0 || data_out.is_null() {
                *br = 0;
                return 0;
            }

            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            let remaining = st.body.len().saturating_sub(st.offset);
            if remaining == 0 {
                *br = 0;
                return 0; // EOF
            }
            let n = remaining.min(bytes_to_read as usize);
            // SAFETY: CEF guarantees `data_out` is writable for at least `bytes_to_read`
            // bytes for the duration of this call; we copy `n <= bytes_to_read` and return.
            unsafe {
                std::ptr::copy_nonoverlapping(st.body.as_ptr().add(st.offset), data_out, n);
            }
            st.offset += n;
            *br = n as ::std::os::raw::c_int;
            1
        }

        fn cancel(&self) {
            let mut st = self.state.lock().unwrap_or_else(|e| e.into_inner());
            // Mark cancelled for the deferred `cont()` task (also on the IO thread) to skip a
            // request CEF has already aborted.
            st.cancelled = true;
            st.abandoned.cancel();
            st.body = Vec::new();
            st.offset = 0;
        }
    }
}

// Resumes the CEF request once the fetch has populated the shared state. Skips a request CEF
// already cancelled (checked on the IO thread, where it serialises with `cancel()`).
wrap_task! {
    struct StoreContinueTask {
        callback: Callback,
        state: Arc<Mutex<ProxyState>>,
    }
    impl Task {
        fn execute(&self) {
            if self.state.lock().unwrap_or_else(|e| e.into_inner()).cancelled {
                return;
            }
            self.callback.cont();
        }
    }
}
