//! Mobile-client command handlers (`proc_*`).
//!
//! These are the per-command bodies dispatched from
//! [`super::QueueManager::dispatch`]. Splitting them into their own file
//! keeps `mod.rs` focused on the state machine, its effects, and HTTP
//! orchestration while the command semantics live here.
//!
//! Methods stay on `QueueManager` via a separate `impl` block: Rust allows
//! a type's implementation to be spread across any number of files inside
//! the same module. Visibility is `pub(super)`: `dispatch` in `mod.rs`
//! can call them, but nothing outside the queue module can.

use serde::Deserialize;

use super::parse_fault;
use super::http::{ConnectRoot, PutReply, RootKind};
use super::media::resolve_media_url;
use super::next_media_seq;
use super::{
    NamedMedia, PendingChange, QueueChange, QueueChangeReason, QueueInfo, QueueManager,
    QueueNotification, QueueNotifyEvent, QueueState, RequestResult, http,
};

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
        let info = match payload.get("queueInfo").map(QueueInfo::deserialize) {
            Some(Ok(info)) => Some(info),
            Some(Err(e)) => {
                crate::verr!(
                    "[connect::queue] loadCloudQueue: queueInfo refused: {}",
                    parse_fault(&e)
                );
                None
        self.sync_auth_from_server_info();
            }
            None => {
                crate::verr!("[connect::queue] loadCloudQueue without a queueInfo");
                None
            }
        };
        let current = match payload.get("currentMediaInfo").map(NamedMedia::deserialize) {
            Some(Ok(media)) => Some(media),
            Some(Err(e)) => {
                crate::verr!(
                    "[connect::queue] loadCloudQueue: currentMediaInfo refused: {}",
                    parse_fault(&e)
                );
                None
            }
            None => None,
        };

        // TIDAL's receiver drops the queue it holds before fetching any window, the same queue
        // sent again included (`loadCloudQueue` 0x49a410 in its 2.48.0 receiver).
        self.bump_queue_gen();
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

        // If a currentMediaInfo is provided, send it to PlaybackController directly.
        if let Some(current) = payload.get("currentMediaInfo") {
            crate::vprintln!("[connect::queue] currentMediaInfo raw: {}", current);
            match serde_json::from_value::<MediaInfo>(current.clone()) {
                Ok(mut media) => {
                    crate::vprintln!(
                        "[connect::queue] currentMediaInfo parsed: id={} media={}",
                        media.item_id,
                        media.media_id
                    );
                    self.current_media_id_hint = Some(media.media_id.clone());
                    self.current_item_id_hint = Some(media.item_id.clone());
                    resolve_media_url(&self.http, self.content_server.as_ref(), &mut media).await;
                    let seq = next_media_seq();
                    self.outbox.push(QueueNotifyEvent::SetMedia {
                        media_info: media,
                        media_seq_no: seq,
                    });
                }
                Err(e) => {
                    crate::vprintln!("[connect::queue] currentMediaInfo parse FAILED: {}", e);
                }
            }
        }
    }

    pub(super) async fn proc_load_media(&mut self, payload: &serde_json::Value) {
        crate::vprintln!(
            "[connect::queue] loadMedia: hasMediaInfo={}",
            payload.get("mediaInfo").is_some()
        );
        self.state = QueueState::Loading;
        self.bump_queue_gen();

        if let Some(mi) = payload.get("mediaInfo")
            && let Ok(mut media) = serde_json::from_value::<MediaInfo>(mi.clone())
        {
            resolve_media_url(&self.http, self.content_server.as_ref(), &mut media).await;
            let seq = next_media_seq();
            self.state = QueueState::Loaded;
            self.outbox.push(QueueNotifyEvent::SetMedia {
                media_info: media,
                media_seq_no: seq,
            });
        }
    }

    /// The controller's pick in its queue, which may lie past the window: the reload then centres
    /// on the picked track, the window found around it giving its place.
    pub(super) async fn proc_select_queue_item(&mut self, payload: &serde_json::Value) {
        self.state = QueueState::Moving;
        self.bump_queue_gen();
        self.point_cursor_at(&named);


            resolve_media_url(&self.http, self.content_server.as_ref(), &mut media).await;
            let seq = next_media_seq();
            self.state = QueueState::Loaded;
            self.outbox.push(QueueNotifyEvent::SetMedia {
                media_info: media,
                media_seq_no: seq,
            });

            self.reload_queue_window_around_current().await;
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
        self.bump_queue_gen();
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
        self.bump_queue_gen();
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

        let url = match ConnectRoot::admit_logged(&server.server_url, RootKind::Service)
            .and_then(|root| change.url(&root, &current.queue_id))
        {
            Ok(url) => url,
            Err(e) => {
                crate::verr!("[connect::queue] {change:?}: refused, {e}");
                return Some(RequestResult::Cancelled);
            }
        };
        let body = change.body(&self.current_item_id().unwrap_or_default());
        match http::put_with_auth(&self.http, Some(&server), &url, &body).await {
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
        self.sync_auth_from_server_info();

        // Retry pending request if token was refreshed.
        if let Some(pending) = self.pending_retry.take()
            && let Err(e) = self.retry_pending(&pending.url).await
        {
            crate::vprintln!("[connect::queue] Retry after updateServerInfo failed: {e}");
            self.state = QueueState::Idle;
        }

        // A change refused with a 401 is not sent again: TIDAL's receiver reloads the window
        // with the change applied, then answers it.
        if let Some(pending) = self.pending_change.take() {
            self.queue_info = Some(pending.target);
            self.reload_queue_window_around_current().await;
            self.answer_after_reload(pending.socket_id, pending.request_id);
        }
    }
}
