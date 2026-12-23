mod change;
mod commands;
mod error;
mod http;
mod media;
mod own_session;
mod window;

pub(crate) use change::ModeToggle;
pub(crate) use error::QueueError;
pub(crate) use http::ConnectHttp;

use change::QueueChange;
use media::{Resolution, queue_item_to_named, resolve_media_url};

use std::sync::atomic::{AtomicU32, Ordering};

use super::cast::DeviceKey;
use super::outbox::Outbox;
use crate::connect::types::{
    HttpFailure, LoadSource, MediaInfo, NamedMedia, Opening, QueueChangeReason, QueueInfo,
    QueueItem, QueueNotification, RepeatMode, RequestResult, ServerFailure, ServerInfo,
};
use crate::player::LoadOrigin;
use crate::player::ipc::ListenerAct;

/// Internal state of the queue façade. Kept private to the module, and every
/// transition goes through a `QueueManager` method: external callers can
/// observe effects through `QueueNotifyEvent`, but cannot mutate state
/// directly. Sub-modules (`http.rs`, `media.rs`) take data by reference and
/// never touch this type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum QueueState {
    Idle,
    Loading,
    Moving,
    Loaded,
}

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
    SetNextMedia {
        media_info: MediaInfo,
        media_seq_no: u32,
    },
    SetVolume {
        level: f64,
    },
    SetMute {
        mute: bool,
    },
    QueueGenBumped {
        queue_gen: u64,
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

/// What the receiver makes of a load the SDK on this host asked for during a cast (see
/// `QueueManager::cast_route`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CastRoute {
    /// A listener's pick: play the window's item at `index`, as the controller's own
    /// `selectQueueItem` would.
    Select { index: usize },
    /// The track the cast already plays: the load settles as one that ran, and nothing changes.
    Playing,
    /// A listener's Next: the cast steps as the controller's own `next` makes it. The load is not
    /// run, since it only reloads the entry the page's queue holds.
    Next,
    /// A listener's Previous, as the controller's own `previous`.
    Previous,
    /// A listener's pick the cast does not take: the window does not hold it, or no window is
    /// loaded. TIDAL has already made it the page's queue, which a Play after the cast would
    /// resume: the track the cast plays is announced to the page again, and its queue follows it
    /// back.
    RefusePick,
    /// None of these: an automatic load of another track or with no window loaded, or any load
    /// once the cast is over.
    Refuse,
}

impl CastRoute {
    /// The renderer's answer to load `load_id`, owed exactly once whatever the route: the SDK
    /// waits on it with no timeout. Settled as run when the cast plays that track, refused
    /// otherwise (a step only reloads the page's entry, and is not run either).
    /// `cast_position_ms` is where the cast stands in the track it plays.
    pub(crate) fn answer(
        self,
        load_id: u64,
        cast_position_ms: u64,
    ) -> crate::bridge::PlayerBridgeEvent {
        use crate::bridge::PlayerBridgeEvent;
        match self {
            Self::Playing => {
                PlayerBridgeEvent::cast_routed(load_id, Some(cast_position_ms as f64 / 1000.0))
            }
            Self::Select { .. } => PlayerBridgeEvent::cast_routed(load_id, None),
            Self::Next | Self::Previous | Self::RefusePick | Self::Refuse => {
                PlayerBridgeEvent::cast_owns_player(Some(load_id))
            }
        }
    }
}

/// A step through the controller's queue, whoever takes it: the controller's own `next` or
/// `previous`, or a listener's on this host during a cast.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueueStep {
    Next,
    Previous,
}

pub(crate) struct QueueManager {
    state: QueueState,
    queue_gen: u64,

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
            queue_gen: 0,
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
        }
    }

    /// The session this queue was loaded for is over, and TIDAL's receiver drops its queue then.
    /// Kept, the window, index and hints steer the next session's steps and loads, and the
    /// servers carry the ended phone's tokens. The generation goes on counting.
    pub fn end_session(&mut self) {
        *self = Self {
            queue_gen: self.queue_gen,
            ..Self::new(self.http.clone(), self.outbox.clone())
        };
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

    /// Idle is a load that failed or never began. Loading, between two calls, is one that ended
    /// without a window: none is ever in flight there (see `handle_command`).
    fn queue_loaded(&self) -> bool {
        !matches!(self.state, QueueState::Idle | QueueState::Loading)
    }

    fn refuse(&self, command: &str) -> RequestResult {
        crate::vprintln!(
            "[connect::queue] Refusing {}: no queue loaded (state={:?})",
            command,
            self.state
        );
        RequestResult::NoQueue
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

    /// What a load the SDK on this host asked for becomes while the controller owns the player.
    ///
    /// A listener's act plays as the controller's own would: a pick selects its item (the one track
    /// change a receiver may make), Next/Previous step the queue. A pick outside the window is
    /// refused, a receiver never adding to the controller's queue; `CastRoute` names the rest.
    ///
    /// `owner` is read in the routing loop, the only place a cast is released: selecting for a
    /// session already gone would claim the player back.
    ///
    /// A pick searches from the current item and wraps: of two copies, the one the controller
    /// reaches first wins, and picking the playing track restarts it, as TIDAL does.
    pub fn cast_route(
        &self,
        media_id: &str,
        act: Option<ListenerAct>,
        owner: LoadOrigin,
    ) -> CastRoute {
        if owner != LoadOrigin::Connect {
            return CastRoute::Refuse;
        }
        match act {
            // A step reads no window here: it goes through the gate the controller's own takes
            // (`step`), which refuses it with none loaded.
            Some(ListenerAct::Next) => CastRoute::Next,
            Some(ListenerAct::Previous) => CastRoute::Previous,
            // Refused as a pick with no window loaded too: the page made it its queue whatever
            // state the window is in.
            Some(ListenerAct::Pick) if self.state != QueueState::Loaded => CastRoute::RefusePick,
            None if self.state != QueueState::Loaded => CastRoute::Refuse,
            None => {
                let playing = self
                    .playing_item()
                    .is_some_and(|item| item.media_id == media_id);
                if playing {
                    CastRoute::Playing
                } else {
                    CastRoute::Refuse
                }
            }
            Some(ListenerAct::Pick) => {
                let len = self.queue_items.len();
                let start = self.current_index.unwrap_or(0);
                (0..len)
                    .map(|step| (start + step) % len)
                    .find(|&i| self.queue_items[i].media_id == media_id)
                    .map_or(CastRoute::RefusePick, |index| CastRoute::Select { index })
            }
        }
    }

    fn playing_item(&self) -> Option<&QueueItem> {
        self.current_index.and_then(|i| self.queue_items.get(i))
    }

    /// Play the window's item at `index` for a listener's pick, by the steps `selectQueueItem`
    /// takes for the controller's own. The controller hears of it as it hears of its own:
    /// through the `notifyMediaChanged` the load sends.
    pub async fn select_pick(&mut self, index: usize) {
        self.state = QueueState::Moving;
        self.bump_queue_gen();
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

    /// Every track this receiver plays goes through here: resolved, then announced.
    async fn play(&mut self, named: NamedMedia, opening: Opening) {
        let resolution = resolve_media_url(&self.http, self.content_server.as_ref(), &named).await;
        self.announce(named, opening, resolution);
    }

    /// Hands the playback a resolved track, or a refused one for it to fail. A 401 also tells
    /// the session's phones, which renew the token, and keeps the track for that token. Any
    /// newer track supplants the one kept. Any other refusal TIDAL answered goes to the phones too.
    fn announce(&mut self, named: NamedMedia, opening: Opening, resolution: Resolution) {
        self.pending_media = None;
        let (media_info, source) =
            match resolution {
                Resolution::Resolved {
                    media,
                    source,
                    device,
                } => {
                    if let Some(device) = device {
                        self.outbox.push(QueueNotifyEvent::DeviceKnown { device });
                    }
                    (media, Some(source))
                }
                Resolution::Refused { media, by_server } => {
                    if let Some(refusal) = by_server {
                        self.outbox.push(QueueNotifyEvent::ToSession(
                            Self::content_server_refusal(refusal.status, &refusal.body),
                        ));
                    }
                    (media, None)
                }
                Resolution::TokenExpired { media, body } => {
                    self.outbox
                        .push(QueueNotifyEvent::ToSession(Self::content_server_refusal(
                            401, &body,
                        )));
                    self.pending_media = Some((named, opening));
                    (media, None)
                }
            };
        self.outbox.push(QueueNotifyEvent::SetMedia {
            media_info,
            source,
            media_seq_no: next_media_seq(),
            opening,
        });
    }

    /// A stop or an ended session drops the track a 401 kept: a late token must not bring it
    /// back.
    pub fn cancel_pending_media(&mut self) {
        self.pending_media = None;
    }

    /// The controller's play or pause, for the track a 401 kept.
    pub fn play_pending_media(&mut self, play: bool) {
        if let Some((_, opening)) = &mut self.pending_media {
            opening.play = play;
        }
    }

    /// The controller's seek, for the track a 401 kept: past its end, it opens at the start.
    pub fn seek_pending_media(&mut self, position_ms: u64) {
        if let Some((named, opening)) = &mut self.pending_media {
            let duration = named.metadata.as_ref().and_then(|m| m.duration);
            *opening = Opening::of_cast(Some(position_ms), Some(opening.play), duration);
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

    /// PlaybackController requests next media for gapless.
    pub async fn on_request_next_media(&mut self) {
        if let Some(idx) = self.current_index {
            let next_idx = idx + 1;
            if next_idx < self.queue_items.len() {
                let media = MediaInfo::from(queue_item_to_named(&self.queue_items[next_idx]));
                let seq = next_media_seq();
                self.outbox.push(QueueNotifyEvent::SetNextMedia {
                    media_info: media,
                    media_seq_no: seq,
                });
            }
        }
    }

    // Command handlers (`proc_*`) live in `commands.rs` as a separate
    // `impl QueueManager` block to keep this file focused on the state
    // machine and orchestration.

    fn bump_queue_gen(&mut self) {
        self.queue_gen += 1;
        self.outbox.push(QueueNotifyEvent::QueueGenBumped {
            queue_gen: self.queue_gen,
        });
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

    /// Takes the server infos `payload` carries. One that does not parse is refused and the one
    /// in place kept: wiping it would cost every later track its URL.
    fn adopt_server_infos(&mut self, payload: &serde_json::Value) -> PushedInfos {
        PushedInfos {
            content: adopt_server_info(&mut self.content_server, payload, "contentServerInfo"),
            queue: adopt_server_info(&mut self.queue_server, payload, "queueServerInfo"),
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

    fn content_server_refusal(status: u16, body: &str) -> serde_json::Value {
        let notification =
            QueueNotification::NotifyContentServerError(HttpFailure::new(status, body));
        serde_json::to_value(&notification).unwrap_or_default()
    }

    /// A queue is over, as when the server refuses a change: what it owned goes with it, its held
    /// change answered cancelled. Servers and the generation outlive it; the caller bumps the
    /// generation, which is what voids the gapless slot. Every field is named on purpose.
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
            queue_gen: _,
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

/// Which server infos a payload replaced: only a fresh one replays what a 401 kept waiting.
#[derive(Clone, Copy, Debug)]
struct PushedInfos {
    content: bool,
    queue: bool,
}

/// Where the track named by `item_id`, else `media_id`, sits in `items`.
fn cursor_in(items: &[QueueItem], item_id: Option<&str>, media_id: Option<&str>) -> Option<usize> {
    item_id
        .and_then(|id| items.iter().position(|item| item.item_id == id))
        .or_else(|| media_id.and_then(|id| items.iter().position(|item| item.media_id == id)))
}

/// Puts the `key` server info of `payload` in `slot`. Absent leaves the slot; one that does not
/// parse is logged without its value, which carries tokens, and leaves the slot too.
fn adopt_server_info(
    slot: &mut Option<ServerInfo>,
    payload: &serde_json::Value,
    key: &str,
) -> bool {
    let Some(raw) = payload.get(key) else {
        return false;
    };
    match parse_payload::<ServerInfo>(raw) {
        Ok(info) => {
            *slot = Some(info);
            true
        }
        Err(fault) => {
            crate::verr!("[connect::queue] {key} refused, the one in place kept: {fault}");
            false
        }
    }
}

/// Parses a payload part as `T`. A refusal names the field and the kind of what stood there, never
/// its value: values carry tokens, and serde's own message quotes the value it choked on.
fn parse_payload<'a, T: serde::Deserialize<'a>>(raw: &'a serde_json::Value) -> Result<T, String> {
    serde_path_to_error::deserialize(raw).map_err(|e| {
        let at = e.path().to_string();
        let message = e.inner().to_string();
        match message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split_once('`'))
        {
            Some((field, _)) => format!("{at}: no {field}"),
            None => format!("{at}: found {}", kind_at(raw, e.path())),
        }
    })
}

fn kind_at(raw: &serde_json::Value, path: &serde_path_to_error::Path) -> &'static str {
    use serde_path_to_error::Segment;
    let mut at = Some(raw);
    for segment in path.iter() {
        at = at.and_then(|value| match segment {
            Segment::Map { key } => value.get(key),
            Segment::Seq { index } => value.get(index),
            _ => None,
        });
    }
    at.map_or("nothing", kind)
}

fn kind(value: &serde_json::Value) -> &'static str {
    use serde_json::Value;
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

fn next_media_seq() -> u32 {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue.rs"]
mod tests;
