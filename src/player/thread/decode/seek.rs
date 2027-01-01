//! Moving the reader for a seek, then answering every seek the move stands for, refused or not.

use super::{DecodeContext, DecodeEvent};
use crate::player::thread::output::AudioPipeline;
use std::sync::atomic::Ordering::Relaxed;
use symphonia::core::codecs::audio::AudioDecoder;
use symphonia::core::formats::{SeekMode, SeekTo};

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
pub(super) enum SeekOutcome {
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

pub(super) fn do_decode_seek(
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
    ctx.buffer.seek_taken(gen_id);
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

/// The seek `push_until_settled` takes. Built fresh at each call site rather than held
/// across the loop: the code between those calls uses the same reader, decoder and pipeline
/// directly, and a value keeping all three borrowed would collide with every one of them.
pub(super) fn seek_closure<'a, 'c>(
    format: &'a mut dyn symphonia::core::formats::FormatReader,
    decoder: &'a mut dyn AudioDecoder,
    pipeline: &'a mut Option<AudioPipeline>,
    ctx: &'a DecodeContext<'c>,
) -> impl FnMut(f64, u32) -> SeekOutcome + 'a {
    // No folded generations here: this seek was taken mid-push, one at a time, and whatever is
    // queued behind it is read by the command loop, which folds its own bursts.
    move |time, gen_id| do_decode_seek(time, gen_id, &[], format, decoder, pipeline, ctx)
}
