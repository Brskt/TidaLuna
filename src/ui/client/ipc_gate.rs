use crate::app_state::{IpcCallback, IpcMessage};
use crate::ipc::caller::Caller;
use crate::ipc::player::{LoggableRequest, handle_ipc_message, parse_ipc_request};
use crate::ipc::plugin::{handle_plugin_ipc, ipc_callback_err, ipc_callback_ok};
use crate::plugins::outbound::MAX_MESSAGE_BYTES;
use crate::ui::nav::PageKind;
use cef::wrapper::message_router::{BrowserSideCallback, BrowserSideHandler};
use cef::*;
use std::sync::{Arc, Mutex};
use std::time::Instant;

/// True unless the frame is `External` (untrusted origin). `cefQuery` reaches every
/// frame: privileged channels are gated here in Rust, not by JS wrapper isolation.
fn frame_is_trusted(frame: &Option<Frame>, memo: &Mutex<Option<(String, bool)>>) -> bool {
    let Some(frame) = frame else {
        return false;
    };
    let url = crate::ui::token_filter::userfree_to_string(&frame.url());
    trusted_via_memo(&mut memo.lock().unwrap_or_else(|e| e.into_inner()), url)
}

/// A hit requires the freshly fetched URL to match byte-for-byte;
/// interleaving frames can only thrash the memo, never get a stale verdict.
fn trusted_via_memo(memo: &mut Option<(String, bool)>, url: String) -> bool {
    if let Some((cached_url, verdict)) = memo.as_ref()
        && *cached_url == url
    {
        return *verdict;
    }
    let verdict = PageKind::classify(&url).is_trusted();
    *memo = Some((url, verdict));
    verdict
}

/// Channels that mutate auth/session/plugin state or expose a host capability -
/// refused from untrusted frames. Single source of truth for the `cefQuery` path
/// and `ipc::player` log-redaction; page-chrome stays open.
pub(crate) fn is_privileged_channel(channel: &str) -> bool {
    channel.starts_with("jsrt.")
        || channel.starts_with("connect.")
        || channel.starts_with("updater.")
        || channel.starts_with("settings.")
        || channel.starts_with("plugin.")
        || channel.starts_with("proxy.")
        || channel.starts_with("tidal.")
        || channel.starts_with("__Luna.")
        || channel.starts_with("__LunaNative.")
        || channel.starts_with("player.devices.")
        || channel == "player.parse_dash"
        || channel == "window.navigate_self"
        || channel == "window.open_url"
}

/// Largest request an untrusted frame may send. It has no legitimate sender at all: the bound only
/// keeps its parse on the UI thread short.
const UNTRUSTED_MAX_REQUEST_BYTES: usize = 1 << 20;

/// Largest request a frame of this trust may send; a larger one is refused unparsed (the parse
/// runs on the UI thread). A trusted frame needs [`MAX_MESSAGE_BYTES`] for plugin bodies.
fn request_limit(trusted: bool) -> usize {
    if trusted {
        MAX_MESSAGE_BYTES
    } else {
        UNTRUSTED_MAX_REQUEST_BYTES
    }
}

/// The channel in a form safe to log. `__LunaNative.<token>` carries the capability reaching one
/// registered native module, and the redaction contract covers args only: without this the token
/// lands in the persistent sink, where pasting a log into an issue hands out a working handle.
pub(crate) fn log_safe_channel(channel: &str) -> &str {
    if channel.starts_with("__LunaNative.") {
        return "__LunaNative.<token>";
    }
    channel
}

/// Channels answered by their handler. Any other invoke is answered "ok" before its handler runs,
/// which a page waiting on the reply would take for the work being done.
fn is_invoke_channel(channel: &str) -> bool {
    channel.starts_with("plugin.")
        || channel.starts_with("proxy.")
        || channel.starts_with("jsrt.")
        || channel.starts_with("tidal.")
        || channel.starts_with("__Luna.")
        || channel.starts_with("__LunaNative.")
        || channel.starts_with("updater.")
        || channel.starts_with("connect.")
        || channel == "player.parse_dash"
        || channel == "settings.video_codec_state"
        || channel == "settings.video_codec_ask"
        || channel == "settings.set_video_codec"
        || channel == "settings.audio_cache_state"
        || channel == "settings.set_audio_cache_enabled"
        || channel == "settings.set_audio_cache_size"
        || channel == "settings.plugin_update_at_boot"
        || channel == "settings.store_repair"
        || channel == "settings.autostart_state"
        || channel == "settings.set_autostart"
        || channel == "settings.close_to_tray_state"
        || channel == "settings.set_close_to_tray"
}

/// Privileged-frame gate decision: an untrusted frame's privileged channel is refused
/// (403 if a reply is awaited, else a silent ack). Applied uniformly: a channel
/// cannot slip the gate by being absent from the dispatch list.
#[derive(Debug, PartialEq, Eq)]
enum PrivilegedGate {
    Allow,
    Refuse403,
    DropAck,
}

fn privileged_gate(privileged: bool, trusted: bool, has_id: bool) -> PrivilegedGate {
    if privileged && !trusted {
        if has_id {
            PrivilegedGate::Refuse403
        } else {
            PrivilegedGate::DropAck
        }
    } else {
        PrivilegedGate::Allow
    }
}

/// An invoke's callback that logs each answer it forwards: the code, the time and the length,
/// never the body, which may carry a plugin's data. The caller is who the request claims to be.
struct LoggedCallback {
    inner: IpcCallback,
    query_id: i64,
    request: String,
    caller: String,
    started: Instant,
}

impl LoggedCallback {
    fn wrap(inner: IpcCallback, query_id: i64, msg: &IpcMessage) -> IpcCallback {
        let caller = match Caller::resolve(msg) {
            Caller::Plugin { plugin_id, .. } => plugin_id,
            Caller::Unattributed => "unattributed".to_owned(),
        };
        Arc::new(Mutex::new(Self {
            inner,
            query_id,
            request: LoggableRequest(msg).to_string(),
            caller,
            started: Instant::now(),
        }))
    }

    fn log(&self, answer: std::fmt::Arguments<'_>) {
        crate::vprintln!(
            "[IPC]    #{} {} from {}: {answer} in {} ms",
            self.query_id,
            self.request,
            self.caller,
            self.started.elapsed().as_millis()
        );
    }

    fn forward(&self, answer: impl FnOnce(&dyn BrowserSideCallback)) {
        answer(&*self.inner.lock().unwrap_or_else(|e| e.into_inner()));
    }
}

impl BrowserSideCallback for LoggedCallback {
    fn success_str(&self, response: &str) {
        self.forward(|inner| inner.success_str(response));
        self.log(format_args!("ok, {} bytes", response.len()));
    }

    fn success_binary(&self, data: &[u8]) {
        self.forward(|inner| inner.success_binary(data));
        self.log(format_args!("ok, {} binary bytes", data.len()));
    }

    fn failure(&self, error_code: i32, error_message: &str) {
        self.forward(|inner| inner.failure(error_code, error_message));
        self.log(format_args!("failed {error_code}"));
    }
}

/// The invoke's callback, wrapped to log its answer when the level asks for IPC lines.
fn logged(callback: IpcCallback, query_id: i64, msg: &IpcMessage) -> IpcCallback {
    if crate::logging::log_level() < 1 {
        return callback;
    }
    LoggedCallback::wrap(callback, query_id, msg)
}

#[derive(Default)]
pub(in crate::ui) struct IpcQueryHandler {
    // Mutex only because the shared handler's Sync bound demands it;
    // on_query_str is UI-thread-only; the lock never contends.
    frame_trust_memo: Mutex<Option<(String, bool)>>,
}

impl BrowserSideHandler for IpcQueryHandler {
    fn on_query_str(
        &self,
        _browser: Option<Browser>,
        frame: Option<Frame>,
        query_id: i64,
        request: &str,
        _persistent: bool,
        callback: Arc<Mutex<dyn cef::wrapper::message_router::BrowserSideCallback>>,
    ) -> bool {
        let trusted = frame_is_trusted(&frame, &self.frame_trust_memo);
        let limit = request_limit(trusted);
        if request.len() > limit {
            // An untrusted frame could spend the shared budget of ungated lines on these.
            if trusted {
                crate::verr!(
                    "[IPC]    Refused a {}-byte request, limit {limit}",
                    request.len()
                );
            } else {
                crate::vprintln!(
                    "[IPC]    Refused a {}-byte request from an untrusted frame, limit {limit}",
                    request.len()
                );
            }
            ipc_callback_err(&callback, 413, "IPC request too large");
            return true;
        }
        if let Some(msg) = parse_ipc_request(request) {
            // Privileged channels: trusted frame only. Refuse req-resp (403); drop
            // fire-and-forget with an ack (no consumer, but the cefQuery must resolve).
            match privileged_gate(
                is_privileged_channel(&msg.channel),
                trusted,
                msg.id.is_some(),
            ) {
                PrivilegedGate::Refuse403 => {
                    ipc_callback_err(&callback, 403, "IPC restricted to TIDAL frames");
                    return true;
                }
                PrivilegedGate::DropAck => {
                    crate::vprintln!(
                        "[IPC]    Dropped privileged fire-and-forget from untrusted frame: {}",
                        log_safe_channel(&msg.channel)
                    );
                    ipc_callback_ok(&callback, "ok");
                    return true;
                }
                PrivilegedGate::Allow => {}
            }

            // `connect.*` is main-frame-only: a subframe must not drive the controller.
            // Req-resp gets 403; fire-and-forget is dropped with an ack.
            if msg.channel.starts_with("connect.")
                && frame.as_ref().map(|f| f.is_main() == 0).unwrap_or(true)
            {
                if msg.id.is_some() {
                    ipc_callback_err(&callback, 403, "Connect IPC restricted to main frame");
                } else {
                    crate::vprintln!(
                        "[IPC]    Dropped connect.* fire-and-forget from non-main frame: {}",
                        msg.channel
                    );
                    ipc_callback_ok(&callback, "ok");
                }
                return true;
            }

            // Req-resp plugin/connect dispatch (trusted by the gate above).
            if msg.id.is_some() && is_invoke_channel(&msg.channel) {
                let callback = logged(callback, query_id, &msg);
                if msg.channel.starts_with("connect.") {
                    crate::connect::ipc::handle_connect_invoke(msg, callback);
                } else {
                    handle_plugin_ipc(msg, query_id, callback);
                }
                return true;
            }

            handle_ipc_message(&msg);
        } else {
            ipc_callback_err(&callback, 400, "IPC request does not parse");
            return true;
        }

        ipc_callback_ok(&callback, "ok");
        true
    }

    /// CEF's contract: once a query is cancelled, explicitly or by browser destruction,
    /// navigation or a renderer crash, no reference to its callback may be kept and none of
    /// its methods may run.
    ///
    /// Honoured for the channels in `pending_ipc_callbacks`: a cancel stops a read outright, and a
    /// write, download or plugin message box only while it waits for a permit. Other async handlers
    /// rely on the wrapper's `detach()` plus a `Weak` (a late answer is a no-op), and run on.
    fn on_query_canceled(&self, _browser: Option<Browser>, _frame: Option<Frame>, query_id: i64) {
        crate::vprintln!("[IPC]    #{query_id} cancelled");
        crate::ipc::plugin::drop_ipc_callback(query_id);
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/client/ipc_gate.rs"]
mod tests;
