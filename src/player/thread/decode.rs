use super::output::AudioPipeline;
use super::seek_epoch::SeekEpoch;
use super::{DecodeCommand, DecodeEvent};
use crate::player::buffer::{RamBuffer, ReadStop};
use crate::player::packet_failure::{PacketFailure, classify_packet_failure};
use crate::player::rewindable::rewindable;
use crate::player::source_format::SourceFormat;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::{AudioDecoder, AudioDecoderOptions};
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, SeekMode, SeekTo};
use symphonia::core::io::MediaSourceStream;
use symphonia::core::meta::MetadataOptions;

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

/// A command that ends a push, taken off the channel and owed to the caller. `Resume` is
/// absent on purpose: it changes nothing while samples are still flowing.
#[derive(Debug, Clone, Copy, PartialEq)]
enum PushInterrupt {
    Stop,
    Pause,
    Seek(f64, u32),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum PushOutcome {
    /// Every sample reached the ring.
    Drained,
    /// The push stopped here, and this command is still unhandled. The count is how many
    /// samples reached the ring; a producer that cannot replay its output needs it to know
    /// what is left to deliver.
    Interrupted(PushInterrupt, usize),
}

/// How long a push waits on a full ring before it looks again. The ring holds two seconds of
/// audio, and a command ends the wait at once.
const FULL_RING_WAIT: Duration = Duration::from_millis(100);

/// The one path samples take to the ring. A push that cannot answer `Stop` leaves a decode
/// thread nothing can retire, and both callers need that handling.
fn push_samples(
    samples: &[f32],
    producer: &mut rtrb::Producer<f32>,
    epoch: &SeekEpoch,
    cmd_rx: &mpsc::Receiver<DecodeCommand>,
    decoded_samples: &AtomicU64,
    first_push_logged: &mut bool,
) -> PushOutcome {
    let mut offset = 0;
    let mut received = None;
    while offset < samples.len() {
        if let Some(cmd) = received.take().or_else(|| cmd_rx.try_recv().ok()) {
            let interrupt = match cmd {
                DecodeCommand::Stop => Some(PushInterrupt::Stop),
                DecodeCommand::Pause => Some(PushInterrupt::Pause),
                DecodeCommand::Seek(time, gen_id) => Some(PushInterrupt::Seek(time, gen_id)),
                DecodeCommand::Resume => None,
            };
            if let Some(interrupt) = interrupt {
                return PushOutcome::Interrupted(interrupt, offset);
            }
        }

        // Gated until the callback adopted the last seek: audio pushed before its drain would be
        // drained with the old position's. The command poll above keeps running while gated.
        if !epoch.caught_up() {
            std::thread::sleep(Duration::from_millis(1));
            continue;
        }
        let available = producer.slots();
        if available == 0 {
            match cmd_rx.recv_timeout(FULL_RING_WAIT) {
                Ok(cmd) => received = Some(cmd),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Nobody is left to send a `Stop`, and waiting again would return at once.
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    return PushOutcome::Interrupted(PushInterrupt::Stop, offset);
                }
            }
            continue;
        }

        let to_write = (samples.len() - offset).min(available);
        match producer.write_chunk_uninit(to_write) {
            Ok(chunk) => {
                offset += chunk.fill_from_iter(samples[offset..offset + to_write].iter().copied());
                decoded_samples.fetch_add(to_write as u64, Relaxed);
                if !*first_push_logged {
                    *first_push_logged = true;
                    crate::vprintln!("[DECODE] First push to ring buffer: {} samples", to_write);
                }
            }
            // Unreachable as called: the ring refuses only a count above the slots it re-reads
            // for itself, `to_write` never exceeds the count read a line above, and only the
            // consumer moves the head, always freeing more. Yielding rather than failing keeps
            // that from becoming fatal.
            Err(_) => std::thread::sleep(Duration::from_millis(1)),
        }
    }
    PushOutcome::Drained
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

#[derive(Debug, Clone, Copy)]
struct DecodeContext<'a> {
    track_id: u32,
    source_rate: u32,
    output_rate: u32,
    output_channels: u16,
    epoch: &'a SeekEpoch,
    decoded_samples: &'a AtomicU64,
    event_tx: &'a mpsc::Sender<DecodeEvent>,
}

/// Where the decoder stands right now, from the counter it shares with the ring. Used for
/// the two outcomes that leave it untouched; the landing branch reports the timestamp the
/// reader actually returned, which is exact at the source rate rather than the output one.
fn undisturbed_position_secs(ctx: &DecodeContext) -> f64 {
    let frames = ctx.decoded_samples.load(Relaxed) / ctx.output_channels.max(1) as u64;
    frames as f64 / ctx.output_rate.max(1) as f64
}

/// Whether the seek moved the reader. A refusal leaves it exactly where it was, which is what
/// tells a caller still holding unpushed samples that they are wanted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeekOutcome {
    Moved,
    Refused,
}

/// Answer every generation one reader move stands for.
///
/// Each seek this move stands for gets one answer carrying its own generation, a folded one
/// included, at the position reached. The player settles on the newest only (`seek_ack_gen`):
/// folding never changes the answer it acts on.
fn answer_seeks(
    ctx: &DecodeContext,
    gens: impl IntoIterator<Item = u32>,
    position: f64,
    refused: bool,
) {
    for gen_id in gens {
        let _ = ctx.event_tx.send(DecodeEvent::SeekComplete {
            gen_id,
            position,
            refused,
        });
    }
}

fn do_decode_seek(
    time: f64,
    gen_id: u32,
    superseded: &[u32],
    format: &mut dyn symphonia::core::formats::FormatReader,
    decoder: &mut dyn AudioDecoder,
    pipeline: &mut Option<AudioPipeline>,
    ctx: &DecodeContext,
) -> SeekOutcome {
    // Folded generations answer first, in dispatch order, and the surviving one last: the order
    // the seeks were asked in, as without folding.
    let answered = || superseded.iter().copied().chain(std::iter::once(gen_id));
    let seek_start = std::time::Instant::now();
    let Some(time_pos) = symphonia::core::units::Time::try_from_secs_f64(time) else {
        crate::vprintln!("[SEEK]   invalid seek target: {time}");
        answer_seeks(ctx, answered(), undisturbed_position_secs(ctx), true);
        return SeekOutcome::Refused;
    };
    let seek_to = SeekTo::Time {
        time: time_pos,
        track_id: Some(ctx.track_id),
    };
    match format.seek(SeekMode::Coarse, seek_to) {
        Ok(seeked) => {
            let seek_dur = seek_start.elapsed();
            decoder.reset();
            if let Some(p) = pipeline {
                p.reset();
            }
            ctx.epoch.bump();
            let actual_ts = seeked.actual_ts.get() as u64;
            let out_ts = actual_ts * ctx.output_rate as u64 / ctx.source_rate as u64;
            ctx.decoded_samples
                .store(out_ts * ctx.output_channels as u64, Relaxed);
            answer_seeks(
                ctx,
                answered(),
                actual_ts as f64 / ctx.source_rate.max(1) as f64,
                false,
            );
            let seek_ms = seek_dur.as_secs_f64() * 1000.0;
            if seek_ms >= 1.0 {
                crate::vprintln!("[SEEK]   decode: {:.0}ms (ts: {})", seek_ms, actual_ts);
            } else {
                crate::vprintln!(
                    "[SEEK]   decode: {:.0}µs (ts: {})",
                    seek_dur.as_micros(),
                    actual_ts
                );
            }
            SeekOutcome::Moved
        }
        Err(e) => {
            answer_seeks(ctx, answered(), undisturbed_position_secs(ctx), true);
            crate::vprintln!("[SEEK]   symphonia seek failed: {e}");
            SeekOutcome::Refused
        }
    }
}

/// How a push of one buffer ended. `Paused` carries what the ring has not taken: neither the
/// pipeline nor the reader hands those samples back a second time; dropping them here
/// drops them for the track.
#[derive(Debug, Clone, PartialEq)]
enum PushRun {
    Drained,
    Stopped,
    Paused(Vec<f32>),
    /// A seek moved the reader, which makes what is left the old position's audio.
    Moved,
}

/// Pushes a whole buffer and owns the retain-or-drop rule its callers kept diverging on: a
/// refused seek leaves the reader on these samples and the rest still goes through; a moved
/// one makes them the old position's; a pause owes them back. Seeking arrives as a closure so
/// the rule can be exercised without a container to demux.
fn push_until_settled(
    samples: &[f32],
    producer: &mut rtrb::Producer<f32>,
    epoch: &SeekEpoch,
    cmd_rx: &mpsc::Receiver<DecodeCommand>,
    decoded_samples: &AtomicU64,
    first_push_logged: &mut bool,
    mut seek: impl FnMut(f64, u32) -> SeekOutcome,
) -> PushRun {
    let mut from = 0usize;
    loop {
        match push_samples(
            &samples[from..],
            producer,
            epoch,
            cmd_rx,
            decoded_samples,
            first_push_logged,
        ) {
            PushOutcome::Drained => return PushRun::Drained,
            PushOutcome::Interrupted(PushInterrupt::Stop, _) => return PushRun::Stopped,
            PushOutcome::Interrupted(PushInterrupt::Pause, written) => {
                return PushRun::Paused(samples[from + written..].to_vec());
            }
            PushOutcome::Interrupted(PushInterrupt::Seek(time, gen_id), written) => {
                if seek(time, gen_id) == SeekOutcome::Moved {
                    return PushRun::Moved;
                }
                from += written;
            }
        }
    }
}

/// The seek [`push_until_settled`] takes. Built fresh at each call site rather than held
/// across the loop: the code between those calls uses the same reader, decoder and pipeline
/// directly, and a value keeping all three borrowed would collide with every one of them.
fn seek_closure<'a, 'c>(
    format: &'a mut dyn symphonia::core::formats::FormatReader,
    decoder: &'a mut dyn AudioDecoder,
    pipeline: &'a mut Option<AudioPipeline>,
    ctx: &'a DecodeContext<'c>,
) -> impl FnMut(f64, u32) -> SeekOutcome + 'a {
    // No folded generations here: this seek was taken mid-push, one at a time, and whatever is
    // queued behind it is read by the command loop, which folds its own bursts.
    move |time, gen_id| do_decode_seek(time, gen_id, &[], format, decoder, pipeline, ctx)
}

/// Which deliberate stop ended a read, if that is what ended it. Asked of the error's payload
/// rather than of its kind, because `ErrorKind::Other` is a shared vocabulary: the buffer keeps
/// every real failure out of it by naming discipline alone, and symphonia mints its own `Other`
/// inside the Vorbis bit reader. The payload is put there by the site that knew why.
fn requested_stop(e: &symphonia::core::errors::Error) -> Option<ReadStop> {
    match e {
        symphonia::core::errors::Error::IoError(io) => ReadStop::from_io(io),
        _ => None,
    }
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
                if requested_stop(&e).is_some()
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

    let decode_ctx = DecodeContext {
        track_id,
        source_rate,
        output_rate,
        output_channels,
        epoch: &epoch,
        decoded_samples: &decoded_samples,
        event_tx: &event_tx,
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
                if let Some(stop) = requested_stop(&e) {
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
#[path = "../../../tests/unit/player/thread/decode.rs"]
mod tests;
