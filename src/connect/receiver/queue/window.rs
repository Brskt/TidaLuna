use super::http::ConnectRoot;
use super::{QueueError, QueueManager, QueueNotifyEvent, QueueState, cursor_in, http};
use crate::connect::receiver::dump::Dump;
use crate::connect::types::{QueueItem, QueueNotification, RepeatMode, ServerFailure};

impl QueueManager {
    /// Clamp a peer-requested queue-window size; a malicious controller could
    /// otherwise request an enormous window.
    const MAX_QUEUE_WINDOW: u32 = 500;

    pub(super) async fn load_queue_window(
        &mut self,
        item_id: Option<&str>,
        before_size: u32,
        after_size: u32,
    ) {
        let before_size = before_size.min(Self::MAX_QUEUE_WINDOW);
        let after_size = after_size.min(Self::MAX_QUEUE_WINDOW);
        // A newer load supplants the window an earlier 401 left waiting.
        self.window_awaits_token = false;
        let qs = match &self.queue_server {
            Some(qs) => qs.clone(),
            None => {
                crate::vprintln!("[connect::queue] No queue server info");
                self.state = QueueState::Idle;
                return;
            }
        };

        let queue_id = self
            .queue_info
            .as_ref()
            .map(|qi| qi.queue_id.as_str())
            .unwrap_or("");
        let (before, after) = (before_size.to_string(), after_size.to_string());
        let mut query = vec![
            ("beforesize", before.as_str()),
            ("aftersize", after.as_str()),
            ("onlyactives", "true"),
        ];
        if let Some(id) = item_id {
            query.push(("itemid", id));
        }
        let url = match ConnectRoot::admit_logged(&qs.server_url)
            .and_then(|root| root.url(&[queue_id, "window"], &query))
        {
            Ok(url) => url,
            Err(e) => {
                crate::verr!("[connect::queue] Queue window refused: {e}");
                self.window_failed(&e);
                return;
            }
        };

        crate::vprintln!("[connect::queue] HTTP GET {}", url.url);
        match http::get_with_auth(&self.http, self.queue_server.as_ref(), &url).await {
            Ok(response) => {
                crate::vprintln!("[connect::queue] Queue window response OK");
                crate::vprintln3!("[connect::queue] Queue window: {}", Dump(&response));
                self.process_queue_window_response(response).await;
            }
            Err(e) => {
                crate::vprintln!("[connect::queue] Queue window fetch failed: {e}");
                self.window_failed(&e);
            }
        }
    }

    /// A window that did not come: the controller hears why. A 401 waits for the controller's
    /// next queue server info, which fetches the window again; TIDAL's receiver never refreshes
    /// a token itself (`QueueWindowLoader::onReceived`, 2.48.0).
    pub(super) fn window_failed(&mut self, error: &QueueError) {
        self.state = QueueState::Idle;
        self.window_awaits_token = matches!(error, QueueError::TokenExpired { .. });
        self.notify_queue_server_error(ServerFailure::from(error));
    }

    async fn process_queue_window_response(&mut self, response: serde_json::Value) {
        crate::vprintln!(
            "[connect::queue] Processing queue window: keys={:?}",
            response.as_object().map(|o| o.keys().collect::<Vec<_>>())
        );
        if let Some(items) = response
            .get("items")
            .or_else(|| response.get("mediaInfos"))
            .and_then(|v| v.as_array())
        {
            crate::vprintln!("[connect::queue] Raw items count: {}", items.len());
            if let Some(first) = items.first() {
                crate::vprintln!(
                    "[connect::queue] First item keys: {:?}",
                    first.as_object().map(|o| o.keys().collect::<Vec<_>>())
                );
            }
            let raw = items.len();
            let mut dropped = 0usize;
            let parsed: Vec<QueueItem> = items
                .iter()
                .filter_map(|v| match serde_json::from_value::<QueueItem>(v.clone()) {
                    Ok(item) => Some(item),
                    Err(e) => {
                        dropped += 1;
                        crate::vprintln!("[connect::queue] Dropped unparseable item: {e}");
                        None
                    }
                })
                .collect();
            // A window where every item failed to parse would otherwise replace a
            // good queue with an empty one and leave current_index dangling; keep
            // the previous queue instead of advancing into nothing.
            if parsed.is_empty() && raw > 0 {
                crate::vprintln!(
                    "[connect::queue] All {raw} items failed to parse; keeping previous queue"
                );
                self.state = if self.queue_items.is_empty() {
                    QueueState::Idle
                } else {
                    QueueState::Loaded
                };
                return;
            }
            if dropped > 0 {
                crate::vprintln!(
                    "[connect::queue] Parsed {} of {raw} items ({dropped} dropped)",
                    parsed.len()
                );
            }
            self.queue_items = parsed;
            self.window_holds_head = response
                .get("includes_head")
                .and_then(|v| v.as_bool())
                .unwrap_or(false);
        }

        // The response's itemId first, then the hints; the hints stay what the controller named.
        // A window without the current track leaves no index: an old one would name another item.
        let item_id_hint = response
            .get("itemId")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string())
            .or_else(|| self.current_item_id_hint.clone());
        let found = cursor_in(
            &self.queue_items,
            item_id_hint.as_deref(),
            self.current_media_id_hint.as_deref(),
        );
        self.current_index = found;
        {
            crate::vprintln!(
                "[connect::queue] Resolve current_index: item_hint={:?} media_hint={:?} found={:?} first_item_id={} first_media_id={}",
                item_id_hint.as_deref().unwrap_or("?"),
                self.current_media_id_hint.as_deref().unwrap_or("?"),
                found,
                self.queue_items
                    .first()
                    .map(|i| i.item_id.as_str())
                    .unwrap_or("?"),
                self.queue_items
                    .first()
                    .map(|i| i.media_id.as_str())
                    .unwrap_or("?")
            );
        }

        // Update queue info fields if present
        if let Some(ref mut info) = self.queue_info {
            if let Some(qi) = response.get("queueId").and_then(|v| v.as_str()) {
                info.queue_id = qi.to_string();
            }
            if let Some(rm) = response.get("repeatMode").and_then(|v| v.as_str()) {
                info.repeat_mode = RepeatMode::from_controller(rm);
            }
            if let Some(sh) = response.get("shuffle").and_then(|v| v.as_bool()) {
                info.shuffled = sh;
            }
        }

        self.state = QueueState::Loaded;

        // Notify clients
        if let Some(ref qi) = self.queue_info {
            let notification = QueueNotification::NotifyQueueChanged {
                queue_info: qi.clone(),
            };
            if let Ok(msg) = serde_json::to_value(&notification) {
                self.outbox.push(QueueNotifyEvent::ToSession(msg));
            }
        }
        self.announce_modes();
    }

    pub(super) async fn reload_queue_window_around_current(&mut self) {
        if let Some(ref qi) = self.queue_info {
            let before = qi.max_before_size;
            let after = qi.max_after_size;
            self.load_queue_window(self.current_item_id().as_deref(), before, after)
                .await;
        }
    }

    pub(super) async fn maybe_extend_queue_window(&mut self) {
        if let (Some(idx), Some(qi)) = (self.current_index, &self.queue_info) {
            let remaining = self.queue_items.len().saturating_sub(idx + 1);
            if remaining <= 2 {
                let before = qi.max_before_size;
                let after = qi.max_after_size;
                self.load_queue_window(self.current_item_id().as_deref(), before, after)
                    .await;
            }
        }
    }
}
