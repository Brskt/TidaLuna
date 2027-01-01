//! Playing a track of the window after a step, a listener's pick, or the end of the one before.

use super::media::queue_item_to_named;
use super::{QueueManager, QueueState};
use crate::connect::types::{Opening, RepeatMode, RequestResult};

/// A step through the controller's queue, whoever takes it: the controller's own `next` or
/// `previous`, or a listener's on this host during a cast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueStep {
    Next,
    Previous,
}

impl QueueManager {
    /// A step through the controller's queue, whoever asks: its own `next` or `previous`, or a
    /// listener's during a cast. Refused with no queue loaded, as every command on the queue, and
    /// with no track of it to step from: a step that does nothing is not answered done.
    pub async fn step(&mut self, step: QueueStep) -> RequestResult {
        if !self.queue_loaded() || self.current_index.is_none() {
            return self.refuse(&format!("{step:?}"));
        }
        match step {
            QueueStep::Next => self.skip_next().await,
            QueueStep::Previous => self.skip_previous().await,
        }
        RequestResult::Done
    }

    /// PlaybackController signals track ended.
    pub async fn on_media_ended(&mut self) {
        if let Some(idx) = self.current_index {
            // Check repeat mode first
            if let Some(ref qi) = self.queue_info
                && qi.repeat_mode == RepeatMode::One
            {
                self.send_set_media(idx).await;
                return;
            }

            self.advance_to_next(idx).await;
        }
    }

    /// Controller sends "next" - skip to next track (ignores repeat-one).
    async fn skip_next(&mut self) {
        crate::vprintln!(
            "[connect::queue] skip_next: current_index={:?} queue_items={}",
            self.current_index,
            self.queue_items.len()
        );
        if let Some(idx) = self.current_index {
            self.advance_to_next(idx).await;
        }
    }

    /// Controller sends "previous" - skip to previous track.
    async fn skip_previous(&mut self) {
        if self.current_index == Some(0) && !self.window_holds_head {
            // The queue may go on before this window. A failed load sets `Idle`, which refuses
            // every later step, though the items held are still good.
            let held = self.state;
            self.reload_queue_window_around_current().await;
            self.state = held;
        }
        if let Some(idx) = self.current_index {
            if idx > 0 {
                self.current_index = Some(idx - 1);
            } else if let Some(ref qi) = self.queue_info
                && qi.repeat_mode == RepeatMode::All
                && !self.queue_items.is_empty()
            {
                self.current_index = Some(self.queue_items.len() - 1);
            } else {
                // Already at start, replay current
                self.current_index = Some(0);
            }
            if let Some(new_idx) = self.current_index {
                self.send_set_media(new_idx).await;
            }
        }
    }

    /// Play the window's item at `index` for a listener's pick, by the steps `selectQueueItem`
    /// takes for the controller's own. The controller hears of it as it hears of its own:
    /// through the `notifyMediaChanged` the load sends.
    pub async fn select_pick(&mut self, index: usize) {
        self.current_index = Some(index);
        self.send_set_media(index).await;
        self.state = QueueState::Loaded;
        self.reload_queue_window_around_current().await;
    }

    /// Advance from `idx` to the next track, wrapping with RepeatAll.
    async fn advance_to_next(&mut self, idx: usize) {
        let next_idx = idx + 1;
        if next_idx < self.queue_items.len() {
            self.current_index = Some(next_idx);
            self.send_set_media(next_idx).await;
            self.maybe_extend_queue_window().await;
        } else if let Some(ref qi) = self.queue_info
            && qi.repeat_mode == RepeatMode::All
            && !self.queue_items.is_empty()
        {
            self.current_index = Some(0);
            self.send_set_media(0).await;
        } else {
            crate::vprintln!("[connect::queue] End of queue");
        }
    }

    /// Send SetMedia for the item at the given queue index.
    async fn send_set_media(&mut self, idx: usize) {
        if let Some(item) = self.queue_items.get(idx) {
            self.current_media_id_hint = Some(item.media_id.clone());
            self.current_item_id_hint = Some(item.item_id.clone());
            let named = queue_item_to_named(item);
            self.play(named, Opening::FROM_START).await;
        }
    }
}
