//! A load of the track that the thread has committed: answered without a new pipeline, unless the
//! thread let go of the track since.

use crate::player::PlayerEvent;
use crate::player::thread::{PlayerThread, retained_track};

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(in crate::player::thread) fn handle_reassert_resume(
        &mut self,
        want_play: bool,
        product_id: Option<String>,
        track_id: String,
        read_gen: u32,
    ) {
        // The caller matched a mirror of this thread's state. Here the state is known: a track
        // this thread dropped (release, failure, idle release) while the retained slot still
        // names it is loaded again for that page, as of `read_gen`, which a later mint outranks.
        self.own_events_of(read_gen);
        let held = self.has_track && self.current_track_id.as_deref() == Some(track_id.as_str());
        if !held
            && let Some(retained) = retained_track()
            && crate::player::canonical_track_id(&retained.track.url) == track_id
        {
            crate::vprintln!(
                "[LOAD]   re-assert names {}, which this thread no longer holds; reloading",
                crate::util::fmt::short_id(&track_id, 60)
            );
            self.orphaned = false;
            let play = want_play || self.resume_on_reassert;
            self.request_replay(retained.track, read_gen, play);
            return;
        }
        // Applied only while `track_id` still names the committed track (see the field
        // docs on `ReassertResume`). Erasing instead of refreshing would cost a
        // quality-swapped track its name, and a generation cannot stand in for the id
        // match: the newer load mints its generation before this command is minted.
        let names_committed = self.current_track_id.as_deref() == Some(track_id.as_str());
        if !names_committed {
            crate::vprintln!(
                "[LOAD]   re-assert names {}, committed is {:?}; keeping the live id",
                crate::util::fmt::short_id(&track_id, 60),
                self.current_track_id
                    .as_deref()
                    .map(|id| crate::util::fmt::short_id(id, 60))
            );
        }
        if names_committed && product_id.is_some() {
            self.current_product_id = product_id;
        }
        // A page names the retained track again, by a load of its own.
        if names_committed {
            self.orphaned = false;
        }
        // Same-track re-assert (boombox does stop()+load(same)): its load() awaits
        // `mediaduration` before the instance is seekable, but the idempotent skip
        // never re-runs handle_load: that event is never re-emitted and boombox's
        // load() stalls, dropping later progress-bar seeks. Re-emit Duration (at the
        // committed track's seq), letting the re-load resolve and stay seekable.
        if self.current_duration > 0.0 {
            (self.callback)(PlayerEvent::Duration(
                self.current_duration,
                self.current_seq,
                self.current_product_id.clone(),
            ));
        }
        // Same re-drive for the format snapshot the renderer nulls on every
        // forwarded load (None on ASIO/exclusive-probed tracks -> no stale send).
        if let Some(fmt) = self.last_media_format {
            (self.callback)(fmt.to_event());
        }
        // Resume if the track was playing pre-stop (resume_on_reassert) or the
        // load carried the user's play-intent (want_play); the resume then drives
        // StateChange(Active), resolving boombox's post-duration active await so
        // it applies the assetPosition and completes.
        if self.resume_on_reassert || want_play {
            self.handle_play();
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/load/reassert.rs"]
mod tests;
