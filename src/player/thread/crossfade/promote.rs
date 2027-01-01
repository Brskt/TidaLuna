//! The end of a finished fade: its incoming track becomes the current one.

use crate::player::thread::decode::DecodeCommand;
use crate::player::thread::{PlayerThread, retire_reader};
use crate::player::track_identity::CommittedTrack;
use crate::player::{MediaFormatSnapshot, PlayerEvent};
use std::sync::atomic::Ordering::{Acquire, Relaxed};

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// Make the incoming track the current one. Runs once, at the end of the fade, the only
    /// instant at which any observer sees the change.
    ///
    /// The rings need nothing here: the callback already swapped the incoming consumer into
    /// its primary slot, owning both by move. This moves identity, and nothing else.
    /// `in_played` is the new track's position, not an offset into the stream's lifetime total.
    pub(super) fn promote_crossfade(&mut self, in_played: u64) {
        let Some(mut state) = self.pending_crossfade.take() else {
            return;
        };

        // Retire the outgoing decoder. Same sequence as `stop_decode`, minus its
        // teardown of the cpal stream, which must survive the promotion. The
        // `wake_readers` is not optional: a decoder starved at the download
        // frontier is parked in a read that only re-checks its cancel flag every
        // 5 s, and the join below runs on this thread.
        if let Some(tx) = self.decode_cmd_tx.take() {
            let _ = tx.send(DecodeCommand::Stop);
        }
        retire_reader(&mut self.decode_reader_cancel, self.current_buffer.as_ref());
        if let Some(handle) = self.decode_handle.take() {
            let _ = handle.join();
        }

        // The outgoing track was heard to its end; it owns no resume point any
        // more. Every other "this track is done" path clears this too.
        if let Some(ref prev) = self.current_track_id {
            self.resume_store.clear(prev);
        }

        self.decode_cmd_tx = Some(state.cmd_tx);
        self.decode_event_rx = Some(state.event_rx);
        self.decode_handle = state.handle.take();
        self.decode_reader_cancel = Some(state.reader_cancel);
        self.decoded_samples = state.decoded;
        // Kept for `commit_peeked`, which hands a staged download over only when the fade read it.
        let read = state.buffer.clone();
        self.set_current_buffer(state.buffer);

        // The clock is deliberately NOT rebased here. Only the tick that swapped the rings
        // knows where the swap fell: by the time this thread reads `done` the counter holds
        // the outgoing total plus whatever the promoted ring has since delivered, so any
        // store made here discards audio already heard. `output/mixer.rs` fixes the base instead.
        self.current_duration = state.duration;

        // Clear the completion state, exactly as a load does. It is GUARANTEED to be set
        // here: the swap waits on `out_eof`, raised only by the outgoing decoder's own
        // `Finished`, which sets these two. Carried onto the incoming track they suppress
        // every resume-store write for it and turn a stalled count into a false completion.
        self.pending_complete = false;
        self.drain_watch = Default::default();

        // The governor's totals describe whichever track is current. `written` and
        // `read_pos` are refreshed by the poll loop anyway, but `total_len` and
        // `bitrate_bps` are only ever written by a load. After a fade they stay
        // pinned to the outgoing track and feed real throttle, starvation and
        // preload-gate decisions with the wrong track's numbers.
        if let Some(ref buf) = self.current_buffer {
            let total_len = buf.total_len();
            let bitrate_bps = if self.current_duration > 0.0 {
                (total_len as f64 / self.current_duration) as u64
            } else {
                0
            };
            let bp = self.governor.buffer_progress();
            bp.bitrate_bps.store(bitrate_bps, Relaxed);
            bp.total_len.store(total_len, Relaxed);
            bp.written.store(buf.written(), Relaxed);
            bp.read_pos.store(buf.read_cursor(), Relaxed);
            // Overwriting the totals is not enough to announce a new track: the governor's
            // per-track state was renewed by them returning to zero, which only a load
            // does. Without this the incoming track inherits the head allowance the
            // outgoing one had already spent, and the fade after this one gets no bytes.
            bp.begin_track();
        }

        // The canonical id is derived from the url, the same way every load does it;
        // `TrackInfo` carries no id of its own.
        let track_id = crate::player::canonical_track_id(&state.next.track.url).to_string();
        self.current_track_id = Some(track_id.clone());
        self.current_product_id = state.next.track.product_id.clone();
        // The callback already plays the promoted ring at these; a stream reopened later must too.
        self.current_gains = state.next.track.gains;
        self.current_format = state.next.track.format.clone();
        // Without this, `Player::load`'s idempotent reconcile still names the
        // outgoing track. The frontend re-issuing load() for the track we just
        // faded into then reads as a different track and forces a full rebuild, audibly
        // undoing the fade.
        self.set_committed_track(Some(CommittedTrack {
            id: track_id,
            format: state.next.track.format.clone(),
        }));
        // As after a load: a decode failure may retire this row, and a listen renews its age.
        self.cached = state.cached;
        if state.cached.is_some() {
            crate::player::cache::AudioCache::touch_detached(
                crate::player::canonical_track_id(&state.next.track.url).to_string(),
            );
        }
        // This pair is ordered, and the order is the fix. `commit_peeked` flips the staged
        // buffer's owner to `Playback`, and from that instant a download restart resolves its
        // url through `CURRENT_TRACK`. Published second, a restart landing in between reads the
        // OUTGOING track, fails the identity check, and silently abandons the download feeding
        // the one that just became audible, discovered 30s later as a stall. Published as the
        // pair the fade was handed: a promotion is not a load and bumps nothing.
        let verdict = crate::state::CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publish_promotion(&state.next, state.armed_over);
        // NOW the staged record is spent, because only now has the track it names
        // actually become current. `arm_crossfade` used to do this, and a fade that
        // was cancelled afterwards left the completion path with nothing to advance
        // to. Both fields clear on identity inside; a DIFFERENT track staged during the
        // overlap keeps its bytes (it revokes the fade; only a swap beating that lands here).
        crate::audio::preload::commit_peeked(&state.next.track, &read);

        if let Some(snapshot) = state.media_format {
            self.last_media_format = Some(snapshot);
        }
        // A track shorter than the fade ended during the overlap, and the fade's drain consumed
        // its `Finished`. Replay that here, now the track is current, or it never completes and
        // never reaches the disk cache.
        if state.incoming_finished {
            self.store_finished_ciphertext();
            self.pending_complete = true;
            self.drain_watch = Default::default();
            crate::vprintln!("[XFADE] promoted track had already finished, awaiting its drain");
        }

        match verdict {
            crate::state::PromotionVerdict::Published => {
                self.announce_promotion(in_played, state.duration, state.media_format);
            }
            crate::state::PromotionVerdict::Superseded => {
                crate::vprintln!(
                    "[XFADE] promoted under a newer load; announcing it is that load's job"
                );
            }
        }
    }

    /// What the SDK and Connect hear about a promotion. Withheld under a newer load: whoever
    /// asked for it has already left the transition this `completed` would announce.
    ///
    /// Announced under the seq it inherits, never a fresh one. Every seq is minted by the load or
    /// stop that owns it, on its requester's thread, before this thread handles that command;
    /// minted here, a promotion would outrank a command already in flight, and the renderer drops
    /// every event below the highest it has seen.
    fn announce_promotion(
        &mut self,
        in_played: u64,
        duration: f64,
        media_format: Option<MediaFormatSnapshot>,
    ) {
        crate::vprintln!(
            "[XFADE] promoted, the incoming track is now current ({in_played} samples in)"
        );
        // The incoming track's position, reported in the same breath as the transition.
        // `handleAutomaticTransitionToPreloadedMediaProduct` is the one SDK transition
        // that assigns no `currentTime` of its own, so until a report replaces it every
        // surface still holds the OUTGOING position. Left to the periodic tick it is held
        // twice over, by a 24 ms flush debounce and a 250 ms renderer throttle armed by
        // the outgoing track's last tick. Emitted here it is already pending when
        // `completed` below forces the flush, and both travel in one batch, one JS call.
        //
        // It lands AFTER `completed` there, and the order is LOAD-BEARING: the pending
        // position is appended behind the queued events, and the SDK's `mediastate`
        // listener synchronously calls `finishCurrentMediaProduct`, which reads
        // `endAssetPosition: this.currentTime` for the track that just ended. Deliver the
        // position first and the outgoing track's play statistics report the incoming
        // track's. Identity first, position second: do not "correct" either into leading.
        //
        // Clamped the way the periodic emitter clamps: `state.duration` is a probe
        // estimate, and the overlap is bounded by what remained of the OUTGOING track. A
        // container that undercounts its frames can drain past the duration it declared.
        let position = self.played_position_secs();
        (self.callback)(PlayerEvent::TimeUpdate(
            if self.current_duration > 0.0 {
                position.min(self.current_duration)
            } else {
                position
            },
            self.current_seq,
        ));
        // THREE events, in this order, and the order is a contract TIDAL's own
        // transition handler imposes:
        //
        //   handleAutomaticTransitionToPreloadedMediaProduct() {
        //       await this.nativeEvent(`mediaduration`);   // it blocks HERE
        //       ...
        //       await this.mediaStateChange(`active`);     // then HERE
        //       dispatchEvent(mediaProductTransition)      // only then does the UI move
        //   }
        //
        // `completed` is what makes it enter that handler; without the duration it waits
        // forever and every surface keeps naming the outgoing track while the incoming one
        // plays. The duration looks unnecessary because it does NOT drive the OS media
        // controls (`settle_measured_duration` matches it against metadata still naming the
        // outgoing track). True, and beside the point: what needs it is the SDK's await.
        (self.callback)(PlayerEvent::CrossfadePromoted(
            self.current_seq,
            self.current_product_id.clone(),
        ));
        (self.callback)(PlayerEvent::Duration(
            duration,
            self.current_seq,
            self.current_product_id.clone(),
        ));
        self.duration_announced = true;
        (self.callback)(PlayerEvent::StateChange(
            crate::player::PlaybackState::Active,
            self.current_seq,
        ));
        // Paused between the callback's swap and this call: the SDK needs the `active` above, and
        // would keep it over a silent track.
        if !self.is_playing {
            (self.callback)(PlayerEvent::StateChange(self.idle_state, self.current_seq));
        }

        // The format badge is separate: it is also re-sent verbatim on a re-assert,
        // left alone it keeps describing the outgoing track's codec and bit
        // depth. The snapshot comes from the probe arming already paid for.
        if let Some(snapshot) = media_format {
            (self.callback)(snapshot.to_event());
        }
    }

    /// Adopt a fade the callback has already finished but nobody has acted on yet,
    /// and report whether it promoted.
    ///
    /// The callback ends a fade on its own clock, swapping its consumer and stamping `done`
    /// inside one tick, while everything that reads that stamp runs on this thread. Reading it
    /// from one place keeps the answer identical whichever caller gets there first.
    pub(in crate::player::thread) fn reconcile_completed_crossfade(&mut self) -> bool {
        let Some(word) = self.cpal_xfade.as_ref().map(|x| x.done.load(Acquire)) else {
            return false;
        };
        let Some(completed) = self.fresh_completion(word) else {
            return false;
        };
        self.adopt_completion(completed);
        true
    }

    /// The `(generation, origin)` in `word` if it names a fade nobody has acted on yet. A read
    /// with no effect: the teardown takes it under the offer guard and acts after it.
    pub(super) fn fresh_completion(&self, word: u64) -> Option<(u16, u64)> {
        let (cur_gen, origin) = crate::player::thread::output::unpack_xfade_done(word);
        (cur_gen != 0 && cur_gen != self.xfade_seen_gen).then_some((cur_gen, origin))
    }

    pub(super) fn adopt_completion(&mut self, (cur_gen, origin): (u16, u64)) {
        self.xfade_seen_gen = cur_gen;
        self.promote_crossfade(origin);
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/crossfade/promote.rs"]
mod tests;
