//! Telling the page that a load or a track failed, and dropping what the track leaves.

use std::sync::atomic::Ordering::Relaxed;

use crate::player::thread::{PlayerThread, transport};
use crate::player::{DeviceErrorKind, MediaErrorCode, PlaybackState, PlayerEvent, current_gen};

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// What a track that failed for good leaves: nothing committed, held, playing or pinned, and
    /// Stopped. Left standing, `has_track` and the position answer for a track that is gone, and
    /// a re-assert minted before the failure resumes a pipeline built from a cancelled buffer.
    /// `current_seq` stays: it names the load any event emitted now belongs to.
    pub(in crate::player::thread) fn abandon_failed_load(&mut self) {
        self.set_committed_track(None);
        self.has_track = false;
        self.is_playing = false;
        self.clear_seek_pin();
        #[cfg(not(target_os = "macos"))]
        {
            self.exclusive.seek_tx = None;
            self.asio.seek_tx = None;
        }
        self.current_track_id = None;
        self.played_samples.store(0, Relaxed);
        self.current_duration = 0.0;
        self.idle_state = PlaybackState::Stopped;
        self.governor.buffer_progress().set_playback_active(false);
    }

    /// End the committed track for good, naming its product: the page refuses it, and the
    /// listener's next Play loads it again. `cause` is the device failure reported just before.
    pub(in crate::player::thread) fn end_failed_track(
        &mut self,
        error: String,
        code: MediaErrorCode,
        cause: Option<DeviceErrorKind>,
    ) {
        // A completed fade is adopted here, which renames the product the error must name.
        self.cancel_crossfade();
        (self.callback)(PlayerEvent::MediaError {
            error,
            code,
            seq: self.current_seq,
            product_id: self.current_product_id.clone(),
            cause,
        });
        if !self.duration_announced {
            // 0, not a stale `current_duration`: the SDK's load() awaits a length either way.
            (self.callback)(PlayerEvent::Duration(
                0.0,
                self.current_seq,
                self.current_product_id.clone(),
            ));
        }
        self.abandon_failed_load();
        (self.callback)(PlayerEvent::StateChange(
            PlaybackState::Stopped,
            self.current_seq,
        ));
    }

    pub(in crate::player::thread) fn handle_load_failed(
        &mut self,
        error: String,
        code: MediaErrorCode,
        seq: u32,
        load_gen: u32,
        product_id: Option<String>,
    ) {
        // Superseded load (stop() keeps its task alive; abort is
        // cooperative): checked at processing time, like handle_load's
        // stale-Load gate; it also covers send/process races.
        if load_gen != current_gen() {
            crate::vprintln!("[LOAD #{load_gen}] stale LoadFailed, ignoring");
            return;
        }
        // The failed load's own owner: a cast's that failed is the controller's to hear.
        self.own_events_of(load_gen);
        // No answer for a page's load: no length follows, which leaves the SDK's load() pending
        // for the page to load again. A cast's controller hears it as any failed fetch.
        let pending = code == MediaErrorCode::NoConnection
            && self.event_owner.get() == crate::player::LoadOrigin::Local;
        let code = match code {
            MediaErrorCode::NoConnection if !pending => MediaErrorCode::NoSuchFile,
            code => code,
        };
        // The SDK's reset() left the replaced track paused; a Play would now resume it under
        // the failed product. Ended at this load's seq, the next Play re-arms the failed track.
        let retire = transport::decide_failed_load(self.has_track, self.is_playing)
            == transport::FailedLoad::Retire;
        // Ahead of the error for a pending load: the page's state for it has to outlast Stopped.
        if retire && pending {
            self.handle_release(seq);
        }
        // Error first (cause), then Duration(0) (effect): the SDK's load()
        // awaits `mediaduration` with no timeout, and 0 is its own
        // unknown-duration sentinel.
        // The failed load's own id, carried on the command: this runs before
        // `handle_load`; the thread is still committed to the previous track, and
        // `self.current_product_id` would name it instead.
        (self.callback)(PlayerEvent::MediaError {
            error,
            code,
            seq,
            product_id: product_id.clone(),
            cause: None,
        });
        if pending {
            crate::vprintln!("[LOAD #{load_gen}] no answer: left to the page");
        } else {
            (self.callback)(PlayerEvent::Duration(0.0, seq, product_id));
            if retire {
                self.handle_release(seq);
            }
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/load/failed.rs"]
mod tests;
