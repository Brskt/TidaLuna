//! Routing a load that the SDK on this host asked for during a cast.

use super::{QueueManager, QueueState};
use crate::connect::types::QueueItem;
use crate::player::LoadOrigin;
use crate::player::ipc::ListenerAct;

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

impl QueueManager {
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
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/route.rs"]
mod tests;
