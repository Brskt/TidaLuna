//! The bodies (`proc_*`) of the mobile-client commands that
//! [`super::QueueManager::handle_command`] dispatches.

use super::http::{ConnectRoot, PutReply};
use super::payload::{adopt_server_info, parse_payload};
use super::{
    NamedMedia, Opening, PendingChange, QueueChange, QueueChangeReason, QueueInfo, QueueManager,
    QueueNotification, QueueNotifyEvent, QueueState, RequestResult, http,
};
use crate::connect::types::position_ms;

impl QueueManager {
    /// Everything is parsed before anything changes, then the queue held is dropped whole, even
    /// when the new window fails to come. A `queueInfo` that does not parse loads no queue at all.
    pub(super) async fn proc_load_cloud_queue(&mut self, payload: &serde_json::Value) {
        crate::vprintln!(
            "[connect::queue] loadCloudQueue: contentSI={} queueSI={} queueInfo={} currentMedia={}",
            payload.get("contentServerInfo").is_some(),
            payload.get("queueServerInfo").is_some(),
            payload.get("queueInfo").is_some(),
            payload.get("currentMediaInfo").is_some()
        );
        let info = match payload.get("queueInfo").map(parse_payload::<QueueInfo>) {
            Some(Ok(info)) => Some(info),
            Some(Err(fault)) => {
                crate::verr!("[connect::queue] loadCloudQueue: queueInfo refused: {fault}");
                None
            }
            None => {
                crate::verr!("[connect::queue] loadCloudQueue without a queueInfo");
                None
            }
        };
        let current = match payload
            .get("currentMediaInfo")
            .map(parse_payload::<NamedMedia>)
        {
            Some(Ok(media)) => Some(media),
            Some(Err(fault)) => {
                crate::verr!("[connect::queue] loadCloudQueue: currentMediaInfo refused: {fault}");
                None
            }
            None => None,
        };

        // TIDAL's receiver drops the queue it holds before fetching any window, the same queue
        // sent again included (`loadCloudQueue` 0x49a410 in its 2.48.0 receiver).
        self.reset_queue();
        self.adopt_server_infos(payload);
        // Before the window, which places the index from these hints.
        if let Some(ref media) = current {
            self.point_cursor_at(media);
        }

        if let Some(info) = info {
            let (before, after) = (info.max_before_size, info.max_after_size);
            self.queue_info = Some(info);
            self.state = QueueState::Loading;
            let item_id = current.as_ref().map(|media| media.item_id.clone());
            self.load_queue_window(item_id.as_deref(), before, after)
                .await;
            crate::vprintln!(
                "[connect::queue] Queue window loaded: {} items",
                self.queue_items.len()
            );
        }

        if let Some(named) = current {
            let opening = Opening::of_cast(
                payload.get("position").and_then(position_ms),
                payload.get("autoplay").and_then(|v| v.as_bool()),
                named.metadata.as_ref().and_then(|m| m.duration),
            );
            self.play(named, opening).await;
        }
    }

    pub(super) async fn proc_load_media(&mut self, payload: &serde_json::Value) {
        let Some(named) = Self::named_media_of(payload, "loadMedia") else {
            return;
        };
        self.state = QueueState::Loaded;
        self.play(named, Opening::FROM_START).await;
    }

    /// The controller's pick in its queue, which may lie past the window: the reload then centres
    /// on the picked track, the window found around it giving its place.
    pub(super) async fn proc_select_queue_item(&mut self, payload: &serde_json::Value) {
        let Some(named) = Self::named_media_of(payload, "selectQueueItem") else {
            return;
        };
        self.point_cursor_at(&named);

        self.state = QueueState::Loaded;
        self.play(named, Opening::FROM_START).await;

        self.reload_queue_window_around_current().await;
    }

    /// The track a command's `mediaInfo` names. One absent or not parsing leaves the queue as it
    /// was.
    fn named_media_of(payload: &serde_json::Value, command: &str) -> Option<NamedMedia> {
        match payload.get("mediaInfo").map(parse_payload::<NamedMedia>) {
            Some(Ok(media)) => Some(media),
            Some(Err(fault)) => {
                crate::verr!("[connect::queue] {command}: mediaInfo refused: {fault}");
                None
            }
            None => {
                crate::verr!("[connect::queue] {command} without a mediaInfo");
                None
            }
        }
    }

    /// Takes the loaded queue's `(max_before_size, max_after_size)`: `handle_command` refuses a
    /// refresh with no queue.
    pub(super) async fn proc_refresh_queue(&mut self, (before, after): (u32, u32)) {
        crate::vprintln!(
            "[connect::queue] refreshQueue: currentItemId={:?}",
            self.current_item_id()
        );
        self.state = QueueState::Loading;
        self.load_queue_window(self.current_item_id().as_deref(), before, after)
            .await;

        // The window load updates the info but never drops it.
        let Some(queue_info) = self.queue_info.clone() else {
            return;
        };
        let notification = QueueNotification::NotifyQueueItemsChanged {
            queue_info,
            reason: Some(QueueChangeReason::RefreshRequested),
        };
        if let Ok(msg) = serde_json::to_value(&notification) {
            self.outbox.push(QueueNotifyEvent::ToSession(msg));
        }
    }

    /// A controller's shuffle or repeat change, made as TIDAL's receiver makes it: a PUT to the
    /// queue server, then on success `notifyQueueItemsChanged`, a window reload and the answer.
    /// `None` when the answer is queued with those effects; `socket_id` is `None` for a click here.
    pub(super) async fn proc_change(
        &mut self,
        socket_id: Option<u32>,
        request_id: Option<u64>,
        change: QueueChange,
    ) -> Option<RequestResult> {
        self.cancel_pending_change();
        // A media loaded alone has no cloud queue to change.
        let Some(current) = self.queue_info.clone() else {
            return Some(RequestResult::NoQueue);
        };
        if change.is_in(&current) {
            crate::vprintln!("[connect::queue] {change:?}: already in place");
            return Some(RequestResult::Done);
        }
        let target = change.applied_to(&current);
        let Some(server) = self.queue_server.clone() else {
            crate::verr!("[connect::queue] {change:?}: no queue server");
            return Some(RequestResult::Cancelled);
        };

        let url = match ConnectRoot::admit_logged(&server.server_url)
            .and_then(|root| change.url(&root, &current.queue_id))
        {
            Ok(url) => url,
            Err(e) => {
                crate::verr!("[connect::queue] {change:?}: refused, {e}");
                return Some(RequestResult::Cancelled);
            }
        };
        let body = change.body(&self.current_item_id().unwrap_or_default());
        match http::put_with_auth(&self.http, &server, &url, &body).await {
            Ok(PutReply::Applied) => {
                crate::vprintln!("[connect::queue] {change:?}: applied");
                self.queue_info = Some(target.clone());
                let notification = QueueNotification::NotifyQueueItemsChanged {
                    queue_info: target,
                    reason: Some(change.reason()),
                };
                if let Ok(msg) = serde_json::to_value(&notification) {
                    self.outbox.push(QueueNotifyEvent::ToSession(msg));
                }
                self.announce_modes();
                self.outbox.push(QueueNotifyEvent::ReloadAfterChange {
                    socket_id,
                    request_id,
                });
                None
            }
            Ok(PutReply::TokenExpired { body }) => {
                crate::vprintln!("[connect::queue] {change:?}: 401, waiting for updateServerInfo");
                // To the phone that asked; for a click on this host, to the session's phones, which
                // alone hold a token to send.
                let message = Self::queue_server_refusal(401, &body);
                self.outbox.push(match socket_id {
                    Some(socket_id) => QueueNotifyEvent::ToSocket { socket_id, message },
                    None => QueueNotifyEvent::ToSession(message),
                });
                self.pending_change = Some(PendingChange {
                    socket_id,
                    request_id,
                    target,
                });
                None
            }
            // Answered before the refusal reaches the session's phones, as TIDAL's receiver
            // answers it.
            Ok(PutReply::Refused { status, body }) => {
                crate::verr!("[connect::queue] {change:?}: refused with HTTP {status}");
                self.outbox
                    .push(QueueNotifyEvent::ToSession(Self::queue_server_refusal(
                        status, &body,
                    )));
                self.reset_queue();
                Some(RequestResult::Cancelled)
            }
            // TIDAL's receiver leaves these unanswered until a newer change cancels them: the
            // phone gets that cancel now instead.
            Ok(PutReply::Unhandled { status }) => {
                crate::verr!("[connect::queue] {change:?}: unexpected HTTP {status}");
                Some(RequestResult::Cancelled)
            }
            Err(e) => {
                crate::verr!("[connect::queue] {change:?}: {e}");
                Some(RequestResult::Cancelled)
            }
        }
    }

    /// The window reload that follows a change the queue server took, then its answer. Run by the
    /// routing loop once the change's `notifyQueueItemsChanged` is out: TIDAL's receiver sends
    /// that notification as soon as the PUT succeeds, ahead of the reload.
    pub async fn reload_after_change(&mut self, socket_id: Option<u32>, request_id: Option<u64>) {
        self.reload_queue_window_around_current().await;
        self.answer_after_reload(socket_id, request_id);
    }

    /// The answer to a change once its window reload ends: done if the window came, cancelled
    /// if the reload dropped the queue.
    fn answer_after_reload(&self, socket_id: Option<u32>, request_id: Option<u64>) {
        let result = if self.queue_loaded() {
            RequestResult::Done
        } else {
            RequestResult::Cancelled
        };
        self.answer(socket_id, request_id, result);
    }

    pub(super) async fn proc_update_server_info(&mut self, payload: &serde_json::Value) {
        crate::vprintln!(
            "[connect::queue] updateServerInfo: contentSI={} queueSI={}",
            payload.get("contentServerInfo").is_some(),
            payload.get("queueServerInfo").is_some()
        );
        let pushed = self.adopt_server_infos(payload);

        // A track a 401 kept is played again once a content server info arrives, and only then.
        if pushed.content
            && let Some((named, opening)) = self.pending_media.take()
        {
            crate::vprintln!(
                "[connect::queue] updateServerInfo: replaying {}",
                named.item_id
            );
            self.play(named, opening).await;
        }

        // A change refused with a 401 is not sent again: TIDAL's receiver reloads the window
        // with the change applied, then answers it. That reload is also the window a 401 left
        // waiting, which a queue server info alone fetches again otherwise.
        if let Some(pending) = self.pending_change.take() {
            self.queue_info = Some(pending.target);
            self.reload_queue_window_around_current().await;
            self.answer_after_reload(pending.socket_id, pending.request_id);
        } else if pushed.queue && self.window_awaits_token {
            crate::vprintln!("[connect::queue] updateServerInfo: fetching the window again");
            self.reload_queue_window_around_current().await;
        }
    }

    /// Takes the server infos `payload` carries. One that does not parse is refused and the one
    /// in place kept: wiping it would cost every later track its URL.
    fn adopt_server_infos(&mut self, payload: &serde_json::Value) -> PushedInfos {
        PushedInfos {
            content: adopt_server_info(&mut self.content_server, payload, "contentServerInfo"),
            queue: adopt_server_info(&mut self.queue_server, payload, "queueServerInfo"),
        }
    }
}

/// Which server infos a payload replaced: only a fresh one replays what a 401 kept waiting.
#[derive(Clone, Copy, Debug)]
struct PushedInfos {
    content: bool,
    queue: bool,
}
