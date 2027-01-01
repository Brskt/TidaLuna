//! A load on its way to the thread: what a seek, a pause or a play made meanwhile leaves for it.

use crate::player::thread::PlayerThread;
use crate::player::{PlayerEvent, current_gen};

/// A load on its way to `handle_load`. A seek made meanwhile is for its track: the live pipeline
/// still holds the outgoing one.
pub(in crate::player::thread) struct AwaitedLoad {
    pub(in crate::player::thread) generation: u32,
    pub(in crate::player::thread) seek: Option<f64>,
    /// A pause made meanwhile: the load is delivered without its auto-play.
    pub(in crate::player::thread) paused: bool,
}

/// Apply a `LoadSettled` for `generation`: clear `loading_gen` and any play
/// deferred on it. Gen-matched: a stale settle cannot clear a newer load.
fn settle_load(
    loading_gen: Option<u32>,
    pending_play: Option<u32>,
    generation: u32,
) -> (Option<u32>, Option<u32>) {
    (
        loading_gen.filter(|&g| g != generation),
        pending_play.filter(|&g| g != generation),
    )
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(in crate::player::thread) fn handle_load_started(&mut self, generation: u32) {
        // Accept only the current generation: a stale LoadStarted (a tokio load
        // racing an IPC load) must not regress loading_gen past a newer load/stop.
        if generation == current_gen() {
            self.stopped_gen = None;
            self.abandoned = false;
            self.loading_gen = Some(generation);
            self.awaited_load = Some(AwaitedLoad {
                generation,
                seek: None,
                paused: false,
            });
        }
    }

    /// A pause made while the load was fetched is newer than the intent it carries.
    pub(in crate::player::thread) fn paused_while_fetched(&self, generation: u32) -> bool {
        self.awaited_load
            .as_ref()
            .is_some_and(|load| load.generation == generation && load.paused)
    }

    pub(in crate::player::thread) fn handle_load_settled(&mut self, generation: u32) {
        // A `Load` is sent before its settle: one still awaited here failed or was dropped.
        self.awaited_load
            .take_if(|load| load.generation == generation);
        let (loading_gen, pending_play) =
            settle_load(self.loading_gen, self.pending_play, generation);
        self.loading_gen = loading_gen;
        self.pending_play = pending_play;
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/load/awaited.rs"]
mod tests;
