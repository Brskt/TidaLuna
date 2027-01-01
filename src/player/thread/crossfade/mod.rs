mod cancel;
mod promote;

pub(super) use cancel::IncomingFailure;

use super::PlayerThread;
use super::decode::{DecodeCommand, DecodeEvent, DecodeThreadConfig, spawn_decode_thread};
use super::output::CrossfadeSlot;
use crate::player::buffer::RamBuffer;
use crate::player::{MediaFormatSnapshot, PlayerEvent};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;

/// The incoming track during a fade. Held in ONE `Option` rather than doubling
/// every per-track field, and with its OWN event channel: the shared
/// `decode_event_rx` carries no stream tag; a second producer on it would make
/// every event ambiguous.
pub(super) struct CrossfadeState {
    pub(super) cmd_tx: mpsc::Sender<DecodeCommand>,
    /// Kept, not dropped. Without it the promoted decoder can never report
    /// `SeekComplete` (pinning `seeking` forever and leaving cpal muted) nor
    /// `Finished` (leaving the track with no completion path).
    pub(super) event_rx: mpsc::Receiver<DecodeEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
    reader_cancel: Arc<AtomicBool>,
    decoded: Arc<AtomicU64>,
    /// The incoming track and the load generation it was validated under, as ONE value handed
    /// over already paired by `peek_next_track`, so there is no second read to race. Held as two
    /// fields, the track was validated at the top of `arm_crossfade` and the generation sampled
    /// again at the bottom: a load minting one in between stamped this track with a generation
    /// belonging to a different one, which every replay guard passes. Promotion publishes the
    /// pair untouched, a stale stamp refusing the replay, which is the safe direction.
    pub(super) next: crate::state::RetainedTrack,
    /// The source publication this fade leaves. A load published since then owns the slot.
    armed_over: crate::state::Publication,
    buffer: RamBuffer,
    /// The disk entry `buffer` was read from, `None` for the preload record's own bytes.
    cached: Option<crate::player::cache::Generation>,
    /// Probed at arm time and carried; promotion rebases the clock and the
    /// format badge without a second probe. Both must keep describing the outgoing
    /// track until the swap is final.
    duration: f64,
    media_format: Option<MediaFormatSnapshot>,
    /// The incoming track reached its end DURING the overlap, i.e. it is shorter
    /// than the fade. Its `Finished` is consumed by the fade's own drain, and
    /// promotion has to replay what that event would have done: complete the track
    /// and store its ciphertext.
    pub(super) incoming_finished: bool,
    /// Raised by the preload record this fade was bound to when the page retires it.
    pub(super) name_revoked: Arc<AtomicBool>,
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub(super) fn handle_set_crossfade_secs(&mut self, secs: u8) {
        // Takes effect at the next arming check. A fade already running
        // keeps the length it was armed with rather than changing mid-ramp.
        self.crossfade_secs = secs;
        // The governor sizes what a preload may draw through a shut gate from
        // this: a fade needs its own seconds of the incoming track, even while
        // the gate is shut.
        self.governor.buffer_progress().set_crossfade_secs(secs);
        crate::vprintln!("[XFADE] overlap set to {secs}s");
    }

    /// Load a track's bytes straight from the disk cache, for a fade whose next
    /// track was never staged because the cache already held it.
    ///
    /// The READ is blocking and deliberately on the control thread: the decode threads and the
    /// audio callback are untouched, the ring already holds seconds of audio, and it happens
    /// once per transition. The LOOKUP does not. Arming polls four times a second for the whole
    /// tail of every track, and waiting on the cache mutex at that cadence turns any stall of its
    /// holders (a store's row, a step of an eviction or a Clear) into frozen transport.
    /// `ipc/window.rs` met the same mutex on the UI thread and answered it the same way.
    ///
    /// Busy therefore reads as a miss, which the caller already handles: not yet, ask again
    /// next tick, never a permanent refusal.
    fn read_cached_track(
        &self,
        track: &crate::state::TrackInfo,
    ) -> Option<(
        crate::player::buffer::RamBuffer,
        crate::player::cache::Generation,
    )> {
        let id = crate::player::canonical_track_id(&track.url);
        let seen = crate::state::AUDIO_CACHE
            .try_lock()
            .ok()
            .and_then(|cache| cache.lookup_seen(id))?;
        match crate::player::read_cache_entry(&seen.path, &track.key) {
            Ok(data) => {
                crate::vprintln!(
                    "[XFADE] incoming track read from the cache ({})",
                    crate::player::format_bytes(data.len() as u64)
                );
                let buffer = crate::player::buffer::RamBuffer::from_complete(data);
                Some((buffer, seen.generation))
            }
            // SAY WHY, and ungated. A cut where a fade was expected is otherwise
            // indistinguishable from the feature simply not working, and the reason is
            // the diagnosis.
            Err(crate::player::CacheReadError::Orphaned) => {
                crate::verr!("[XFADE] no cached file behind the index row for {id}");
                None
            }
            Err(crate::player::CacheReadError::Unreadable(why)) => {
                crate::verr!("[XFADE] the cached entry could not be read: {why}");
                None
            }
            // Retired as the load path retires it, or every tick of the tail reads and
            // decrypts the whole file again on this thread.
            Err(crate::player::CacheReadError::Corrupt(why)) => {
                crate::verr!("[XFADE] the cached entry did not decrypt to audio: {why}");
                crate::player::cache::AudioCache::drop_entry_detached(
                    id.to_string(),
                    seen.generation,
                );
                None
            }
        }
    }

    /// Start the incoming track alongside the outgoing one; the callback can then blend them.
    /// Never goes through `load_with_policy`: that mints a generation, aborts the previous
    /// load's task and cancels its download, which is exactly the track a fade has to keep
    /// alive. Every check fails closed, any doubt leaving today's hard cut in place.
    pub(super) fn arm_crossfade(&mut self) {
        if self.pending_crossfade.is_some() || self.crossfade_secs == 0 {
            return;
        }
        // Exclusive and ASIO carry no resampler and must release the device on a
        // format change: neither can host an overlap, nor be taken back during one.
        #[cfg(not(target_os = "macos"))]
        {
            if self.is_exclusive_mode || self.is_asio_mode || self.retake.is_some() {
                return;
            }
        }
        // A failed rebuild leaves the dead stream's link behind; no callback mixes a fade on it.
        if self.cpal_stream.is_none() {
            return;
        }
        let Some(xfade) = self.cpal_xfade.clone() else {
            return;
        };
        // The stream's own generation: the incoming decoder never seeks before promotion (a seek
        // cancels the fade first), and once promoted it is the decoder the callback already watches.
        let Some(epoch) = self.cpal_epoch.clone() else {
            return;
        };

        // The fade can only be as long as the outgoing track still has audio to give. The
        // arming predicate is sticky, so a preload landing a second before the end would
        // otherwise arm the full configured length: the outgoing ring empties,
        // `played_samples` freezes, and the drain check reads that as a finished track,
        // tearing the stream down mid-fade. Clamping makes that unreachable.
        let per_second = self.sample_rate as u64 * self.channels as u64;
        let total_samples = (self.current_duration * per_second as f64) as u64;
        let remaining = total_samples.saturating_sub(self.played_samples.load(Relaxed));

        // The publication this fade leaves, read BEFORE the staged record is validated. A load
        // published after this read makes the promotion yield, the safe direction; read after
        // the validation, a load published in between would pass for the one being left.
        let armed_over = crate::state::CURRENT_TRACK
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .publication();

        // Where the next track's bytes come from. Two sources, not one: `start_preload` SKIPS
        // the fetch when the disk cache already holds the track, so asking the staged copy
        // alone meant a fade could never arm on a cached library. Validated on a BORROW before
        // consuming, because taking first destroyed the staged track on every refusal and left
        // the completion path nothing to auto-load. The generation comes out of this check.
        let Some(crate::state::RetainedTrack {
            track: next,
            load_gen,
        }) = crate::audio::preload::peek_next_track()
        else {
            return;
        };
        // A recorded refusal is a fact about the staged track itself, final for it. Re-deciding
        // every poll tick would repeat the work and the log for the whole tail of the track.
        if self.xfade_refused_url.as_deref() == Some(next.url.as_str()) {
            return;
        }
        let Some(len_samples) =
            crate::player::crossfade::fade_len_samples(per_second, self.crossfade_secs, remaining)
        else {
            // Never recorded: a seek back gives the track its time again. Said once.
            if self.xfade_waiting_url.as_deref() != Some(next.url.as_str()) {
                crate::vprintln!(
                    "[XFADE] only {:.2}s of the track left, falling back to a cut",
                    remaining as f64 / per_second.max(1) as f64
                );
                self.xfade_waiting_url = Some(next.url);
            }
            return;
        };
        // `cached` names the disk entry the bytes came from; `None` for the preload record's
        // own, which the fade is bound to.
        let (peek, cached) = match crate::audio::preload::peek_preloaded() {
            Some(peek) => (peek, None),
            None => {
                // Read it off disk here rather than teaching the preload to stage
                // cached tracks: this keeps the bytes off the heap for everyone who
                // has crossfade off, and the read lands on the control thread, never
                // on the audio callback or the decoder.
                let Some((buffer, generation)) = self.read_cached_track(&next) else {
                    // The one refusal that used to be silent while the three below all
                    // announce themselves, and the most common: it is where a track
                    // whose head has not landed yet, and which is not on disk, ends up.
                    if self.xfade_waiting_url.as_deref() != Some(next.url.as_str()) {
                        self.xfade_waiting_url = Some(next.url.clone());
                        crate::vprintln!(
                            "[XFADE] the next track is neither staged nor cached, waiting"
                        );
                    }
                    // NOT recorded as a refusal: the preload publishes its buffer as
                    // soon as a head lands, so "nothing staged" now means "not yet" as
                    // often as "never". The refusals below stay permanent, describing a
                    // track that will not work rather than one that is not ready.
                    return;
                };
                (
                    crate::audio::preload::PeekedTrack {
                        track: next,
                        buffer,
                    },
                    Some(generation),
                )
            }
        };
        // The incoming decoder always conforms to the stream's rate: the fade
        // itself is never the problem. The guard below is about the aftermath: with a
        // per-track stream, a differing native rate would leave the promoted track
        // stuck at the outgoing track's rate, which is why it still refuses where the
        // rate is not pinned to the device.
        let (duration, media_format) =
            match crate::player::thread::output::probe_audio_format(&peek.buffer) {
                Ok(info)
                    if crate::player::crossfade::crossfade_accepts_rate(
                        info.sample_rate,
                        self.sample_rate,
                        crate::player::thread::output::ENGINE_RATE_IS_PINNED,
                    ) =>
                {
                    (
                        info.duration,
                        Some(crate::player::MediaFormatSnapshot {
                            codec: info.codec,
                            sample_rate: info.sample_rate,
                            output_sample_rate: self.sample_rate,
                            bit_depth: info.bit_depth,
                            channels: info.channels,
                            bytes: peek.buffer.total_len(),
                        }),
                    )
                }
                Ok(info) => {
                    crate::vprintln!(
                        "[XFADE] rate mismatch {} vs {}, falling back to a cut",
                        info.sample_rate,
                        self.sample_rate
                    );
                    self.xfade_refused_url = Some(peek.track.url);
                    return;
                }
                Err(e) => {
                    crate::vprintln!("[XFADE] probe failed ({e}), falling back to a cut");
                    self.xfade_refused_url = Some(peek.track.url);
                    return;
                }
            };
        // The head, not the whole track, is what a fade consumes, and the staged buffer is
        // published while still filling: what has landed NOW is the real limit. Asking for the
        // whole track made a 71 MB one a hard cut for want of the 1.2 MB six seconds of CD
        // FLAC uses. Bytes per second comes from the track's own size and duration.
        let staged = crate::player::crossfade::fade_len_from_staged(
            len_samples,
            peek.buffer.written(),
            peek.buffer.total_len(),
            duration,
            per_second,
        );
        // A fade shorter than the outgoing tail mutes the rest of that tail until the swap.
        // Not recorded as a refusal: a later tick finds less tail and, as a rule, more bytes.
        if staged < len_samples {
            // Said once, as the wait above: the poll runs four times a second for the whole tail.
            if self.xfade_waiting_url.as_deref() != Some(peek.track.url.as_str()) {
                self.xfade_waiting_url = Some(peek.track.url.clone());
                crate::vprintln!(
                    "[XFADE] only {:.2}s of the incoming track buffered, waiting",
                    staged as f64 / per_second.max(1) as f64
                );
            }
            return;
        }

        // Bound before the decoder starts, to the very download it will read: a retire and restage
        // of the same track since the peek keeps the name and swaps the bytes. Not a recorded
        // refusal: the record can come back, and the next tick asks again.
        let Some(name_revoked) =
            crate::audio::preload::bind_fade(&peek.track, cached.is_none().then_some(&peek.buffer))
        else {
            return;
        };
        let buffer = peek.buffer;
        let track = peek.track;

        let ring_size = self.sample_rate as usize * self.channels as usize * 2;
        let (producer, consumer) = rtrb::RingBuffer::new(ring_size);
        let (cmd_tx, cmd_rx) = mpsc::channel();
        let (event_tx, event_rx) = mpsc::channel();
        let decoded = Arc::new(AtomicU64::new(0));
        let reader_cancel = Arc::new(AtomicBool::new(false));

        let Some(handle) = spawn_decode_thread(DecodeThreadConfig {
            buffer: buffer.clone(),
            producer,
            decoded_samples: decoded.clone(),
            cmd_rx,
            event_tx,
            output_rate: self.sample_rate,
            output_channels: self.channels,
            epoch,
            reader_cancel: reader_cancel.clone(),
        }) else {
            self.xfade_refused_url = Some(track.url);
            return;
        };

        // A decode thread starts PAUSED and produces nothing until this arrives.
        // It has to be sent now, not at promotion: the callback needs real audio in
        // the incoming ring throughout the overlap, or the "crossfade" is a plain
        // fade to silence. Safe here because the incoming decoder is fully isolated
        // in its own ring and counters, touching nothing the outgoing track reads.
        if cmd_tx.send(DecodeCommand::Resume).is_err() {
            crate::verr!("[XFADE] the incoming decoder died before it could start");
            reader_cancel.store(true, Relaxed);
            let _ = handle.join();
            return;
        }

        // The staged record is deliberately NOT consumed here. Arming is not the
        // transition: a skip, a seek, a device switch or the incoming decoder failing all
        // leave the outgoing track playing to its real end, and consumed at arm time the
        // completion that followed found nothing staged and stopped dead with the queue
        // intact. It is spent at promotion instead, and nothing is double-served meanwhile,
        // the fade holding an `Arc` clone of the same bytes.

        // Seeded from the current state rather than cleared: the outgoing decoder
        // runs ahead and may already have parked at EOF before the fade arms. Reset
        // to false would then be a lie the callback waits on forever.
        xfade.out_eof.store(self.pending_complete, Relaxed);
        *xfade.attach.lock().unwrap_or_else(|e| e.into_inner()) = Some(CrossfadeSlot {
            consumer,
            len_samples,
            gains: track.gains,
        });
        crate::vprintln!(
            "[XFADE] armed, {:.2}s overlap (setting {}s)",
            len_samples as f64 / per_second.max(1) as f64,
            self.crossfade_secs
        );

        self.pending_crossfade = Some(CrossfadeState {
            cmd_tx,
            event_rx,
            handle: Some(handle),
            reader_cancel,
            decoded,
            next: crate::state::RetainedTrack { track, load_gen },
            armed_over,
            buffer,
            cached,
            duration,
            media_format,
            incoming_finished: false,
            name_revoked,
        });
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/crossfade.rs"]
mod tests;
