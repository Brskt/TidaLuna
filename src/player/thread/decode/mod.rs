use super::output::AudioPipeline;
use super::seek_epoch::SeekEpoch;
use crate::player::buffer::{RamBuffer, ReadStop};
use crate::player::packet_failure::{PacketFailure, classify_packet_failure};
use crate::player::rewindable::rewindable;
use crate::player::source_format::SourceFormat;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::FormatOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

mod push;
mod seek;

use push::{PushRun, push_until_settled};
use seek::{SeekOutcome, do_decode_seek, seek_closure};

#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) enum DecodeCommand {
    /// Target seconds plus the identity minted for this dispatch, echoed back untouched.
    Seek(f64, u32),
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Clone, PartialEq)]
pub(super) enum DecodeEvent {
    /// Track decoded to completion (EOF).
    Finished,
    /// Decode error (non-fatal, logged).
    Error(String),
    /// Bytes stopped arriving and never came back within `RamBuffer::read`'s own budget (six
    /// cycles of a five second wait). Distinct from `Error`, which drops the cache entry and
    /// moves the queue on, where a dead network is neither the track's fault nor a reason to
    /// skip it. Distinct from `Finished` because announcing it as finished makes TIDAL advance.
    NetworkStalled,
    /// The read ended because someone asked it to (a retired reader, or a cancelled buffer).
    /// Distinct from `Error`, which drops the cache entry and raises a media error: a stop the
    /// control thread asked for has nothing to announce and nothing to destroy, the bytes being
    /// good. Distinct from `Finished` because announcing a stop as finished makes TIDAL advance.
    Stopped,
    /// The answer to one dispatched seek. `position` travels with the event because
    /// reading it back off `decoded_samples` at drain time is racy: ordinary decoding
    /// advances that same counter. By the time the player drains the ack it has moved past
    /// the landing point. `refused` says whether the decoder moved at all.
    SeekComplete {
        gen_id: u32,
        position: f64,
        refused: bool,
    },
}

pub(super) struct DecodeThreadConfig {
    pub buffer: RamBuffer,
    pub producer: rtrb::Producer<f32>,
    pub decoded_samples: Arc<AtomicU64>,
    pub cmd_rx: mpsc::Receiver<DecodeCommand>,
    pub event_tx: mpsc::Sender<DecodeEvent>,
    pub output_rate: u32,
    pub output_channels: u16,
    pub epoch: Arc<SeekEpoch>,
    /// Retires this thread's reader. A field rather than a call the spawner has to remember:
    /// a decoder parked in a starved read answers no command, and whoever joins it waits.
    pub reader_cancel: Arc<AtomicBool>,
}

/// `None` when the OS refuses the thread, for the caller to report like any other pipeline
/// failure. Panicking here would unwind the player thread instead, and nothing respawns it:
/// the process keeps running with a transport that answers no command.
pub(super) fn spawn_decode_thread(
    mut cfg: DecodeThreadConfig,
) -> Option<std::thread::JoinHandle<()>> {
    // Bound the reader to this thread here: no spawn site can hand the buffer over
    // without the signal that retires it.
    cfg.buffer = cfg
        .buffer
        .clone()
        .with_reader_cancel(cfg.reader_cancel.clone());
    match std::thread::Builder::new()
        .name("decode".into())
        .spawn(move || {
            decode_loop(cfg);
        }) {
        Ok(handle) => Some(handle),
        Err(e) => {
            crate::verr!("[DECODE] cannot spawn the decode thread: {e}");
            None
        }
    }
}

#[derive(Clone, Copy)]
struct DecodeContext<'a> {
    track_id: u32,
    source_rate: u32,
    output_rate: u32,
    output_channels: u16,
    epoch: &'a SeekEpoch,
    decoded_samples: &'a AtomicU64,
    event_tx: &'a mpsc::Sender<DecodeEvent>,
    buffer: &'a RamBuffer,
}

fn decode_loop(cfg: DecodeThreadConfig) {
    let DecodeThreadConfig {
        buffer,
        mut producer,
        decoded_samples,
        cmd_rx,
        event_tx,
        output_rate,
        output_channels,
        epoch,
        // Bound rather than dropped, because at one site the loop does have to poll it. A read
        // that fails names its stop in the error's payload, which is the precise answer and the
        // one `next_packet` is handed, but symphonia's probe scans for a format marker with
        // `while let Ok(byte) = mss.read_byte()` and discards that error, reporting a missing
        // format reader instead. A stop during the probe is recognisable only from the state it
        // was posted to.
        reader_cancel,
    } = cfg;
    let held = buffer.clone();
    crate::vprintln!("[DECODE] Thread started, probing format...");
    // Cloned before the buffer is boxed into the stream, which consumes it. Cancelling the
    // whole buffer has no reader-side view otherwise, and the probe is where that view is the
    // only one left.
    let stop_state = buffer.clone();
    let mss = MediaSourceStream::new(Box::new(buffer), Default::default());

    let hint = Hint::new();
    let format_opts = FormatOptions::default();
    let metadata_opts = MetadataOptions::default();
    let decoder_opts = AudioDecoderOptions::default();

    let mut format =
        match symphonia::default::get_probe().probe(&hint, mss, format_opts, metadata_opts) {
            Ok(f) => f,
            Err(e) => {
                // A stop lands here too: a fade whose decoder dies before it started retires
                // exactly this reader, and announced as a probe failure it took the track's
                // cache entry down and raised a media error for a track that was readable.
                // Both channels are asked because the probe has two exits: a reader it already
                // chose re-raises the read's error, where the marker scan discards it and only
                // the state still knows.
                if ReadStop::of(&e).is_some()
                    || stop_state.is_cancelled()
                    || reader_cancel.load(Relaxed)
                {
                    crate::vprintln!("[DECODE] Stopped while probing");
                    let _ = event_tx.send(DecodeEvent::Stopped);
                    return;
                }
                let _ = event_tx.send(DecodeEvent::Error(format!("probe failed: {e}")));
                return;
            }
        };
    format = rewindable(format, &stop_state);

    let Some((track, audio_params)) = format.tracks().iter().find_map(|t| match &t.codec_params {
        Some(CodecParameters::Audio(p)) => Some((t, p)),
        _ => None,
    }) else {
        let _ = event_tx.send(DecodeEvent::Error("no audio track found".into()));
        return;
    };

    let track_id = track.id;
    let codec_id = audio_params.codec;
    let source_format = match SourceFormat::of(audio_params) {
        Ok(source_format) => source_format,
        Err(e) => {
            let _ = event_tx.send(DecodeEvent::Error(format!("unusable source format: {e}")));
            return;
        }
    };
    let source_rate = source_format.sample_rate;
    let source_channels = usize::from(source_format.channels);

    let mut decoder =
        match symphonia::default::get_codecs().make_audio_decoder(audio_params, &decoder_opts) {
            Ok(d) => d,
            Err(e) => {
                let _ = event_tx.send(DecodeEvent::Error(format!("codec init failed: {e}")));
                return;
            }
        };

    let mut pipeline = if source_rate != output_rate || source_channels != output_channels as usize
    {
        match AudioPipeline::new(
            source_rate,
            output_rate,
            source_channels,
            output_channels as usize,
        ) {
            Ok(pipe) => {
                crate::vprintln!(
                    "[DECODE] {}: {}Hz/{}ch -> {}Hz/{}ch",
                    if pipe.resamples() {
                        "Resampling"
                    } else {
                        "Channel remap"
                    },
                    source_rate,
                    source_channels,
                    output_rate,
                    output_channels
                );
                Some(pipe)
            }
            Err(e) => {
                let _ = event_tx.send(DecodeEvent::Error(e));
                return;
            }
        }
    } else {
        None
    };

    crate::vprintln!(
        "[DECODE] Probe OK: {} {}Hz/{}ch | output: {}Hz/{}ch",
        super::output::codec_name(codec_id),
        source_rate,
        source_channels,
        output_rate,
        output_channels
    );

    held.start_demuxing();
    let decode_ctx = DecodeContext {
        track_id,
        source_rate,
        output_rate,
        output_channels,
        epoch: &epoch,
        decoded_samples: &decoded_samples,
        event_tx: &event_tx,
        buffer: &held,
    };

    let mut sample_vec: Vec<f32> = Vec::new();
    // The resampler's output, reused across packets like `sample_vec`.
    let mut resampled: Vec<f32> = Vec::new();
    // What a pause cut off mid-packet. It outlives the iteration that decoded it because the
    // packet is gone from the reader by then: `next_packet` returns the one after it.
    let mut carried_tail: Vec<f32> = Vec::new();
    let mut paused = true;
    let mut first_packet_logged = false;
    let mut first_push_logged = false;

    loop {
        // A seek burst (a held arrow key, an unthrottled Connect peer) folds into one reader move
        // to the last target: each earlier one would cost a full `format.seek()`, HTTP range
        // restarts and their silence, for a position already left. The last seek is held until
        // the channel runs dry, when nothing queued can supersede it; `do_decode_seek` still
        // answers every folded generation.
        let mut pending_seek: Option<(f64, u32)> = None;
        let mut superseded: Vec<u32> = Vec::new();

        // Process commands - block when paused (zero CPU), poll when active.
        loop {
            let cmd = match cmd_rx.try_recv() {
                Ok(cmd) => cmd,
                Err(std::sync::mpsc::TryRecvError::Disconnected) => return,
                Err(std::sync::mpsc::TryRecvError::Empty) => {
                    // Nothing left that could supersede it: settle the seek before parking on the
                    // blocking read or leaving for the decode below.
                    if let Some((time, gen_id)) = pending_seek.take() {
                        // A carried tail is the old position's once the reader leaves it.
                        if do_decode_seek(
                            time,
                            gen_id,
                            &superseded,
                            &mut *format,
                            &mut *decoder,
                            &mut pipeline,
                            &decode_ctx,
                        ) == SeekOutcome::Moved
                        {
                            carried_tail.clear();
                        }
                        superseded.clear();
                        continue;
                    }
                    if paused {
                        match cmd_rx.recv() {
                            Ok(cmd) => cmd,
                            Err(_) => return,
                        }
                    } else {
                        break;
                    }
                }
            };
            match cmd {
                DecodeCommand::Seek(time, gen_id) => {
                    if let Some((_, folded)) = pending_seek.replace((time, gen_id)) {
                        superseded.push(folded);
                    }
                }
                DecodeCommand::Pause => {
                    paused = true;
                }
                DecodeCommand::Resume => {
                    crate::vprintln!("[DECODE] Resumed");
                    paused = false;
                }
                DecodeCommand::Stop => {
                    crate::vprintln!("[DECODE] Stop received, exiting");
                    return;
                }
            }
        }

        // The ring drains again: a tail the pause cut off is delivered before anything new is
        // decoded (pushing it after the next packet would play the two out of order).
        if !carried_tail.is_empty() {
            match push_until_settled(
                &carried_tail,
                &mut producer,
                &epoch,
                &cmd_rx,
                &decoded_samples,
                &mut first_push_logged,
                seek_closure(&mut *format, &mut *decoder, &mut pipeline, &decode_ctx),
            ) {
                PushRun::Drained => carried_tail.clear(),
                PushRun::Stopped => return,
                PushRun::Paused(rest) => {
                    carried_tail = rest;
                    paused = true;
                    continue;
                }
                PushRun::Moved => {
                    carried_tail.clear();
                    continue;
                }
            }
        }

        let packet = match format.next_packet() {
            Ok(Some(p)) => p,
            Ok(None) => {
                // What the flush produced and the ring has not taken yet. The pipeline
                // empties its accumulator as it flushes, and a second one hands back
                // nothing: an interrupted tail has to be carried, not re-derived.
                let mut pending_tail: Vec<f32> = Vec::new();
                // End of stream - flush resampler pipeline before signaling completion
                if let Some(ref mut pipe) = pipeline {
                    let flushed = match pipe.flush() {
                        Ok(f) => f,
                        Err(e) => {
                            let _ = event_tx.send(DecodeEvent::Error(e));
                            let _ = event_tx.send(DecodeEvent::Finished);
                            return;
                        }
                    };
                    match push_until_settled(
                        &flushed,
                        &mut producer,
                        &epoch,
                        &cmd_rx,
                        &decoded_samples,
                        &mut first_push_logged,
                        seek_closure(&mut *format, &mut *decoder, &mut pipeline, &decode_ctx),
                    ) {
                        PushRun::Drained => {}
                        PushRun::Stopped => {
                            crate::vprintln!("[DECODE] Stop received during flush, exiting");
                            return;
                        }
                        // A pause does not make these samples uninteresting, it only stops the
                        // ring from draining. Pushing through would wait on a ring nothing
                        // empties; the resume delivers them instead.
                        PushRun::Paused(rest) => {
                            pending_tail = rest;
                            paused = true;
                        }
                        PushRun::Moved => continue,
                    }
                }
                // Only claim the track is delivered once it is. A tail still owed is
                // announced by the resume that finally lets it through.
                if pending_tail.is_empty() {
                    let _ = event_tx.send(DecodeEvent::Finished);
                }
                crate::vprintln!("[DECODE] EOF, parked for seeks");
                // Park rather than return: the reader can still move back before EOF.
                // Returning drops cmd_rx, and a later seek then reaches a dead channel that
                // answers no SeekComplete. A Stop or a dropped sender is the only way out.
                loop {
                    match cmd_rx.recv() {
                        Ok(DecodeCommand::Seek(time, gen_id)) => {
                            // A refusal leaves the reader at EOF with the tail still owed, so
                            // this stays parked to keep it. Pushing it here is not the
                            // alternative: arriving paused, it would wait on a ring the pause
                            // stopped draining.
                            // No folding while parked: the first seek that moves the reader leaves
                            // this loop, and the command loop folds whatever queued behind it.
                            if do_decode_seek(
                                time,
                                gen_id,
                                &[],
                                &mut *format,
                                &mut *decoder,
                                &mut pipeline,
                                &decode_ctx,
                            ) == SeekOutcome::Moved
                            {
                                break;
                            }
                            // The player drops its pending completion on any answer it acts on:
                            // announce it again, unless a paused tail is still owed.
                            if pending_tail.is_empty() {
                                let _ = event_tx.send(DecodeEvent::Finished);
                            }
                        }
                        Ok(DecodeCommand::Pause) => paused = true,
                        Ok(DecodeCommand::Resume) => {
                            paused = false;
                            if pending_tail.is_empty() {
                                continue;
                            }
                            // The output drains the ring again: what the pause cut off can
                            // finish now.
                            match push_until_settled(
                                &pending_tail,
                                &mut producer,
                                &epoch,
                                &cmd_rx,
                                &decoded_samples,
                                &mut first_push_logged,
                                seek_closure(
                                    &mut *format,
                                    &mut *decoder,
                                    &mut pipeline,
                                    &decode_ctx,
                                ),
                            ) {
                                PushRun::Drained => {
                                    pending_tail.clear();
                                    let _ = event_tx.send(DecodeEvent::Finished);
                                }
                                PushRun::Stopped => {
                                    crate::vprintln!(
                                        "[DECODE] Stop received while parked, exiting"
                                    );
                                    return;
                                }
                                PushRun::Paused(rest) => {
                                    pending_tail = rest;
                                    paused = true;
                                }
                                // The reader left the position this tail belongs to, and the
                                // block that owns it ends with this loop.
                                PushRun::Moved => break,
                            }
                        }
                        Ok(DecodeCommand::Stop) => {
                            crate::vprintln!("[DECODE] Stop received while parked, exiting");
                            return;
                        }
                        Err(_) => return,
                    }
                }
                continue;
            }
            Err(symphonia::core::errors::Error::ResetRequired) => {
                decoder.reset();
                continue;
            }
            Err(e) => {
                // Asked for. Nothing here has failed and nothing needs announcing. The
                // handler for `Error` drops the track's cache entry, and the bytes behind a
                // stop are good; guessing wrong here costs a re-download of a track that
                // decoded perfectly, and a media error the listener never earned.
                let stop = ReadStop::of(&e);
                // The command loop above takes the seek, and the reader moves from there.
                if stop == Some(ReadStop::SeekPending) {
                    continue;
                }
                if let Some(stop) = stop {
                    crate::vprintln!("[DECODE] Stopped: {stop}");
                    let _ = event_tx.send(DecodeEvent::Stopped);
                    return;
                }
                match classify_packet_failure(&e) {
                    PacketFailure::Network => {
                        crate::vprintln!("[DECODE] Network stalled: {e}");
                        let _ = event_tx.send(DecodeEvent::NetworkStalled);
                    }
                    PacketFailure::Source => {
                        let _ = event_tx.send(DecodeEvent::Error(format!("packet error: {e}")));
                        let _ = event_tx.send(DecodeEvent::Finished);
                    }
                }
                return;
            }
        };

        if packet.track_id != track_id {
            continue;
        }

        let decoded = match decoder.decode(&packet) {
            Ok(d) => d,
            Err(symphonia::core::errors::Error::DecodeError(e)) => {
                crate::vprintln!("[DECODE] decode error (skipping): {e}");
                continue;
            }
            Err(e) => {
                let _ = event_tx.send(DecodeEvent::Error(format!("decode fatal: {e}")));
                let _ = event_tx.send(DecodeEvent::Finished);
                return;
            }
        };

        let num_frames = decoded.frames();

        sample_vec.clear();
        decoded.copy_to_vec_interleaved::<f32>(&mut sample_vec);
        let source_samples = sample_vec.as_slice();

        if !first_packet_logged {
            first_packet_logged = true;
            crate::vprintln!(
                "[DECODE] First packet: {} frames, {} source samples",
                num_frames,
                source_samples.len()
            );
        }

        let samples_to_push: &[f32] = if let Some(ref mut pipe) = pipeline {
            if let Err(e) = pipe.process_into(source_samples, &mut resampled) {
                let _ = event_tx.send(DecodeEvent::Error(e));
                let _ = event_tx.send(DecodeEvent::Finished);
                return;
            }
            if !first_push_logged && !resampled.is_empty() {
                let (min, max) = resampled
                    .iter()
                    .fold((f32::MAX, f32::MIN), |(mn, mx), &s| (mn.min(s), mx.max(s)));
                crate::vprintln!(
                    "[DECODE] First resampled: {} samples | min={:.6} max={:.6}",
                    resampled.len(),
                    min,
                    max
                );
            }
            &resampled
        } else {
            if !first_push_logged && !source_samples.is_empty() {
                let (min, max) = source_samples
                    .iter()
                    .fold((f32::MAX, f32::MIN), |(mn, mx), &s| (mn.min(s), mx.max(s)));
                crate::vprintln!(
                    "[DECODE] First output (passthrough): {} samples | min={:.6} max={:.6}",
                    source_samples.len(),
                    min,
                    max
                );
            }
            source_samples
        };

        match push_until_settled(
            samples_to_push,
            &mut producer,
            &epoch,
            &cmd_rx,
            &decoded_samples,
            &mut first_push_logged,
            seek_closure(&mut *format, &mut *decoder, &mut pipeline, &decode_ctx),
        ) {
            PushRun::Drained => {}
            PushRun::Stopped => return,
            // The reader is already past this packet and the pipeline has consumed its
            // output: what the pause cut off is carried to the top of the loop. Decoding
            // on without it is what shortened the track by up to a packet per pause.
            PushRun::Paused(rest) => {
                carried_tail = rest;
                paused = true;
            }
            PushRun::Moved => {}
        }
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/decode.rs"]
mod tests;
