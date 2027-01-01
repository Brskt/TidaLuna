mod change;
mod commands;
mod error;
mod http;
mod media;
mod own_session;
mod payload;
mod play;
mod route;
mod step;
mod window;

pub(crate) use change::ModeToggle;
pub(crate) use error::QueueError;
pub(crate) use http::ConnectHttp;
pub(crate) use route::CastRoute;
pub(crate) use step::QueueStep;

use change::QueueChange;

use super::cast::DeviceKey;
use super::outbox::Outbox;
use crate::connect::types::{
    HttpFailure, LoadSource, MediaInfo, NamedMedia, Opening, QueueChangeReason, QueueInfo,
    QueueItem, QueueNotification, RepeatMode, RequestResult, ServerFailure, ServerInfo,
};

/// Internal state of the queue façade. Kept private to the module, and every
/// transition goes through a `QueueManager` method: external callers can
/// observe effects through `QueueNotifyEvent`, but cannot mutate state
/// directly. Sub-modules (`http.rs`, `media.rs`) take data by reference and
/// never touch this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueState {
    Idle,
    Loading,
    Loaded,
}

#[expect(
    clippy::large_enum_variant,
    reason = "`Effect::Queue` boxes the whole event"
)]
pub(crate) enum QueueNotifyEvent {
    /// For the live session's phones alone.
    ToSession(serde_json::Value),
    /// For one phone: the answer to a request it made, or a word about it.
    ToSocket {
        socket_id: u32,
        message: serde_json::Value,
    },
    /// A track to play, with where to load it from: `None` when it did not resolve.
    SetMedia {
        media_info: MediaInfo,
        source: Option<LoadSource>,
        media_seq_no: u32,
        opening: Opening,
    },
    SetVolume {
        level: f64,
    },
    SetMute {
        mute: bool,
    },
    /// The controller's shuffle and repeat modes, for this host's page to show while it plays the
    /// cast: announced with each `queueInfo` the phones hear.
    ModesChanged {
        repeat_mode: RepeatMode,
        shuffled: bool,
    },
    /// The device the cast comes from, known by a token TIDAL answered.
    DeviceKnown {
        device: DeviceKey,
    },
    /// A change the queue server took: the window is reloaded, then the change answered, once
    /// the `notifyQueueItemsChanged` queued ahead of it has gone out (see `reload_after_change`).
    ReloadAfterChange {
        socket_id: Option<u32>,
        request_id: Option<u64>,
    },
}

pub(crate) struct QueueManager {
    state: QueueState,

    http: ConnectHttp,

    content_server: Option<ServerInfo>,
    queue_server: Option<ServerInfo>,

    queue_info: Option<QueueInfo>,
    queue_items: Vec<QueueItem>,
    /// The window starts at the queue's first item (`includes_head`).
    window_holds_head: bool,
    current_index: Option<usize>,
    /// media_id of the currently playing track (from currentMediaInfo).
    /// Used to resolve current_index by matching against queue items' media_id.
    current_media_id_hint: Option<String>,
    /// item_id (UUID) of the currently playing track (from currentMediaInfo).
    /// Used for centering queue window requests around the current item.
    current_item_id_hint: Option<String>,

    outbox: Outbox,

    /// The queue server turned the window down with a 401. The controller's next queue server
    /// info fetches it again; any newer load or a new queue drops it.
    window_awaits_token: bool,

    /// A shuffle or repeat change the queue server turned down with a 401. It waits for the
    /// controller's next `updateServerInfo`, which reloads the window and answers it, as TIDAL's
    /// receiver does; a newer change cancels it.
    pending_change: Option<PendingChange>,

    /// The track `playbackinfo` turned down with a 401. Played again at the controller's next
    /// content server info; any other track, a stop or a new queue drops it.
    pending_media: Option<(NamedMedia, Opening)>,

    /// The last track handed to the playback: a Play on this host after a stop loads it again.
    played: Option<NamedMedia>,
}

struct PendingChange {
    /// The phone that asked, `None` for a click on this host.
    socket_id: Option<u32>,
    request_id: Option<u64>,
    target: QueueInfo,
}

impl QueueManager {
    pub fn new(http: ConnectHttp, outbox: Outbox) -> Self {
        Self {
            state: QueueState::Idle,
            http,
            content_server: None,
            queue_server: None,
            queue_info: None,
            queue_items: Vec::new(),
            window_holds_head: false,
            current_index: None,
            current_media_id_hint: None,
            current_item_id_hint: None,
            outbox,
            window_awaits_token: false,
            pending_change: None,
            pending_media: None,
            played: None,
        }
    }

    /// The session this queue was loaded for is over, and TIDAL's receiver drops its queue then.
    /// Kept, the window, index and hints steer the next session's steps and loads, and the
    /// servers carry the ended phone's tokens.
    pub fn end_session(&mut self) {
        *self = Self::new(self.http.clone(), self.outbox.clone());
    }

    /// Dispatch a command from a mobile client, and say what came of it. `None` when the answer
    /// is queued with the command's effects instead: a shuffle or repeat change is answered
    /// after the notifications it sends, as TIDAL's receiver answers it.
    ///
    /// A command acting on the controller's queue is refused while none is loaded, as TIDAL's
    /// receiver refuses it in its IDLE state. None waits for one: TIDAL's keeps a step back only
    /// until a window load it started lands, and here every load ends inside the call that
    /// started it, none being in flight between two calls. A command kept back would play after
    /// some later load, or never.
    pub async fn handle_command(
        &mut self,
        socket_id: u32,
        request_id: Option<u64>,
        command: &str,
        payload: &serde_json::Value,
    ) -> Option<RequestResult> {
        match command {
            "loadCloudQueue" => self.proc_load_cloud_queue(payload).await,
            "loadMedia" | "loadMediaInfo" => self.proc_load_media(payload).await,
            // No queue means nothing to refresh. A queue a failed window left Idle keeps its info
            // and is refreshed: the only retry a phone has.
            "refreshQueue" => match &self.queue_info {
                None => return Some(self.refuse(command)),
                Some(info) => {
                    let window = (info.max_before_size, info.max_after_size);
                    self.proc_refresh_queue(window).await;
                }
            },
            "updateServerInfo" => self.proc_update_server_info(payload).await,
            "next" => return Some(self.step(QueueStep::Next).await),
            "previous" => return Some(self.step(QueueStep::Previous).await),
            "selectQueueItem" | "setRepeatMode" | "setShuffle" if !self.queue_loaded() => {
                return Some(self.refuse(command));
            }
            "selectQueueItem" => self.proc_select_queue_item(payload).await,
            "setRepeatMode" => {
                let mode = payload
                    .get("repeatMode")
                    .and_then(|v| v.as_str())
                    .map_or(RepeatMode::Off, RepeatMode::from_controller);
                return self
                    .proc_change(Some(socket_id), request_id, QueueChange::Repeat(mode))
                    .await;
            }
            "setShuffle" => {
                let shuffle = payload
                    .get("shuffle")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                return self
                    .proc_change(Some(socket_id), request_id, QueueChange::Shuffle(shuffle))
                    .await;
            }
            // The speaker's, not the queue's: TIDAL's receiver answers them from another
            // component, whatever state its queue is in.
            "setVolume" => {
                if let Some(level) = payload.get("level").and_then(|v| v.as_f64()) {
                    self.outbox.push(QueueNotifyEvent::SetVolume { level });
                }
            }
            "setMute" => {
                if let Some(mute) = payload.get("mute").and_then(|v| v.as_bool()) {
                    self.outbox.push(QueueNotifyEvent::SetMute { mute });
                }
            }
            _ => {
                crate::vprintln!(
                    "[connect::queue] Unknown command: {} (socket {})",
                    command,
                    socket_id
                );
            }
        }
        Some(RequestResult::Done)
    }

    /// Idle is a load that failed or never began. Loading, between two calls, is one that ended
    /// without a window: none is ever in flight there (see `handle_command`).
    fn queue_loaded(&self) -> bool {
        self.state == QueueState::Loaded
    }

    fn refuse(&self, command: &str) -> RequestResult {
        crate::vprintln!(
            "[connect::queue] Refusing {}: no queue loaded (state={:?})",
            command,
            self.state
        );
        RequestResult::NoQueue
    }

    fn current_item_id(&self) -> Option<String> {
        self.current_index
            .and_then(|idx| self.queue_items.get(idx))
            .map(|item| item.item_id.clone())
            .or_else(|| self.current_item_id_hint.clone())
    }

    /// Points the queue at the item the controller named: the hints name it, and the index is
    /// its place in the window, or none when the window lacks it. By its item id alone: another
    /// copy of the same track elsewhere in the queue is another item.
    fn point_cursor_at(&mut self, media: &NamedMedia) {
        self.current_item_id_hint = Some(media.item_id.clone());
        self.current_media_id_hint = Some(media.media_id.clone());
        self.current_index = cursor_in(&self.queue_items, Some(&media.item_id), None);
    }

    /// A newer command supplants the change the queue server held: its phone hears it cancelled.
    fn cancel_pending_change(&mut self) {
        if let Some(replaced) = self.pending_change.take() {
            self.answer(
                replaced.socket_id,
                replaced.request_id,
                RequestResult::Cancelled,
            );
        }
    }

    /// Announce the queue's shuffle and repeat modes to this host's page, as the phones hear them.
    /// Nothing without a queue.
    pub fn announce_modes(&self) {
        if let Some(ref qi) = self.queue_info {
            self.outbox.push(QueueNotifyEvent::ModesChanged {
                repeat_mode: qi.repeat_mode,
                shuffled: qi.shuffled,
            });
        }
    }

    /// A click on this host's shuffle or repeat button during a cast, made as the phone's own
    /// request would be, from the cast's current mode. Refused with no queue loaded, as the
    /// phone's is; no one waits on an answer.
    pub async fn toggle_mode(&mut self, toggle: ModeToggle) {
        if !self.queue_loaded() {
            let _ = self.refuse(&format!("{toggle:?} from this host"));
            return;
        }
        let Some(ref info) = self.queue_info else {
            crate::vprintln!("[connect::queue] {toggle:?} from this host: no cloud queue");
            return;
        };
        let change = toggle.change_from(info);
        let _ = self.proc_change(None, None, change).await;
    }

    /// Queue the answer to a phone's request among the command's effects. A request with no id,
    /// or from this host, gets no answer.
    fn answer(&self, socket_id: Option<u32>, request_id: Option<u64>, result: RequestResult) {
        if let Some(socket_id) = socket_id
            && let Some(rid) = request_id
            && let Ok(message) = serde_json::to_value(result.answer(rid))
        {
            self.outbox
                .push(QueueNotifyEvent::ToSocket { socket_id, message });
        }
    }

    fn queue_server_refusal(status: u16, body: &str) -> serde_json::Value {
        let notification = QueueNotification::NotifyQueueServerError(ServerFailure::Http(
            HttpFailure::new(status, body),
        ));
        serde_json::to_value(&notification).unwrap_or_default()
    }

    /// A queue is over, as when the server refuses a change: what it owned goes with it, its held
    /// change answered cancelled. Servers outlive it. Every field is named on purpose.
    fn reset_queue(&mut self) {
        let Self {
            state,
            queue_info,
            queue_items,
            window_holds_head,
            current_index,
            current_media_id_hint,
            current_item_id_hint,
            pending_media,
            window_awaits_token,
            pending_change: _,
            // The last track outlives the queue it came from.
            played: _,
            http: _,
            content_server: _,
            queue_server: _,
            outbox: _,
        } = self;
        *state = QueueState::Idle;
        *queue_info = None;
        queue_items.clear();
        *window_holds_head = false;
        *current_index = None;
        *current_media_id_hint = None;
        *current_item_id_hint = None;
        *pending_media = None;
        *window_awaits_token = false;
        self.cancel_pending_change();
    }

    fn notify_queue_server_error(&self, failure: ServerFailure) {
        let notification = QueueNotification::NotifyQueueServerError(failure);
        if let Ok(msg) = serde_json::to_value(&notification) {
            self.outbox.push(QueueNotifyEvent::ToSession(msg));
        }
    }
}

/// Where the track named by `item_id`, else `media_id`, sits in `items`.
fn cursor_in(items: &[QueueItem], item_id: Option<&str>, media_id: Option<&str>) -> Option<usize> {
    item_id
        .and_then(|id| items.iter().position(|item| item.item_id == id))
        .or_else(|| media_id.and_then(|id| items.iter().position(|item| item.media_id == id)))
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue.rs"]
mod tests;
