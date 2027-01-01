//! The render thread: takes the commands, feeds the device and tells the player.

use super::stall::StallProbe;
use super::{EVENT_WAIT_RUNNING_MS, RenderContext, RenderState, timed_endpoint};
use crate::player::exclusive::device::{ExclusiveDevice, ExclusiveStream};
use crate::player::exclusive::pcm::{PcmLayout, convert_pcm_frame};
use crate::player::exclusive::{EndpointFailure, ExclusiveCommand, ExclusiveEvent, TAG};
use crate::player::normalization::Normalization;
use std::sync::atomic::{AtomicU32, Ordering::Relaxed};
use std::sync::mpsc::RecvTimeoutError;
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};

/// Wait while priming, spent whole: a stopped clock drains nothing.
const EVENT_WAIT_PRIMING_MS: u32 = 5;
/// Between two looks at a paused stream's device.
const PAUSED_CHECK: Duration = Duration::from_millis(200);

pub(in crate::player::exclusive) fn render_thread<D: ExclusiveDevice>(
    device_id: String,
    cmd_rx: mpsc::Receiver<ExclusiveCommand>,
    event_tx: mpsc::Sender<ExclusiveEvent>,
    gain: Arc<AtomicU32>,
    normalization: Normalization,
) {
    // The only send of an exit: a thread cannot leave with an Err that carries no event.
    if let Err(exit) = render_thread_inner::<D>(device_id, cmd_rx, &event_tx, gain, normalization) {
        let _ = event_tx.send(exit);
    }
}

fn render_thread_inner<D: ExclusiveDevice>(
    device_id: String,
    cmd_rx: mpsc::Receiver<ExclusiveCommand>,
    event_tx: &mpsc::Sender<ExclusiveEvent>,
    gain: Arc<AtomicU32>,
    normalization: Normalization,
) -> Result<(), ExclusiveEvent> {
    let mut device = D::connect(&device_id)?;
    crate::vprintln!("{TAG} render: device '{device_id}' resolved, awaiting StartStream");

    let mut ctx = RenderContext::new();
    let mut diag_logged = false;
    // Startup render-loop diagnostic (LOGS=3): classify each of the first 150
    // Playing iterations to confirm/refute a buffer underrun at startup. Cheap
    // per-iteration counters, a single dump at the end (low observer effect).
    let mut diag_it = 0u32;
    let mut diag_done = false;
    // Iterations spent waiting for the cushion, reset at each start. Sampling this curve
    // tells a steady trickle of PCM apart from one late block, which have opposite causes.
    let mut buf_it = 0u32;
    // The two early exits that skip the cushion check entirely: a render state other than
    // Playing, and an endpoint with no room. Both leave the checkpoints below silent.
    let mut idle_it = 0u32;
    let mut zero_it = 0u32;
    let mut diag_last = Instant::now();
    let mut diag_max_gap = 0u128;
    let mut diag_late = 0u32;
    let (mut diag_s, mut diag_u, mut diag_p, mut diag_f) = (0u32, 0u32, 0u32, 0u32);
    let mut diag_min_rem = usize::MAX;

    let mut stall = StallProbe::new();
    let mut looked = Instant::now();
    loop {
        // Every `continue` in the arms below lands here; this lap is what makes the
        // accounting exhaustive: a call nobody wrapped is still reported, charged to the
        // pass instead of to itself.
        stall.retune(ctx.buffer_size, ctx.pcm_sample_rate);
        stall.lap("render pass");
        match ctx.state {
            RenderState::Idle => {
                // Unbounded by design: with no stream adopted the next command can be
                // minutes away. The wait itself is excluded; only the handling of what it
                // returns is measured.
                stall.park();
                let cmd = cmd_rx.recv();
                stall.arm();
                let handler = match &cmd {
                    Ok(c) => c.label(),
                    Err(_) => "disconnect",
                };
                match cmd {
                    Ok(ExclusiveCommand::StartStream(start)) => {
                        crate::vprintln!(
                            "{TAG} render: StartStream received, opening exclusive stream"
                        );
                        ctx.handle_start_stream(&mut device, event_tx, start)?;
                    }
                    Ok(ExclusiveCommand::ReleaseDevice) => {
                        ctx.release_device(&mut device);
                    }
                    Ok(ExclusiveCommand::Shutdown) | Err(_) => break,
                    // Play/Pause come from the command thread, not the decoder, and can arrive
                    // before the probe-delayed StartStream they belong to. Idle is where that
                    // race is certain: dropping them started a track after a pause request.
                    Ok(ExclusiveCommand::Play { stream_id }) => ctx.apply_play(event_tx, stream_id),
                    Ok(ExclusiveCommand::Pause { stream_id }) => {
                        ctx.apply_pause(event_tx, stream_id)
                    }
                    // Idle is where a startup death is EXPECTED to land: the decoder gave up
                    // before the StartStream that would have left this state. Relaying it is
                    // the whole point, so it sits above the dropped group rather than in it.
                    Ok(ExclusiveCommand::StartupFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                    // The rest is decoder-sent AFTER its own StartStream (`StartupFailed` is
                    // the sole one that precedes it, hence handled just above), so one
                    // reaching idle names a stream already gone. Named rather than
                    // wildcarded, so a new variant is triaged here instead of vanishing.
                    Ok(ExclusiveCommand::PushPcm { .. })
                    | Ok(ExclusiveCommand::EndStream { .. })
                    | Ok(ExclusiveCommand::HoldForSeek { .. })
                    | Ok(ExclusiveCommand::ResetForSeek { .. })
                    | Ok(ExclusiveCommand::SeekFailed { .. })
                    | Ok(ExclusiveCommand::DecodeFailed { .. }) => {}
                }
                stall.lap(handler);
            }

            RenderState::Playing => {
                while let Ok(cmd) = cmd_rx.try_recv() {
                    // Without a lap per command, a handler that overruns is
                    // indistinguishable from a thread blocked on a syscall.
                    let handler = cmd.label();
                    match cmd {
                        ExclusiveCommand::Play { stream_id } => ctx.apply_play(event_tx, stream_id),
                        ExclusiveCommand::Pause { stream_id } => {
                            ctx.apply_pause(event_tx, stream_id)
                        }
                        ExclusiveCommand::StartStream(start) => {
                            ctx.handle_start_stream(&mut device, event_tx, start)?;
                        }
                        ExclusiveCommand::PushPcm {
                            stream_id,
                            pcm_data: data,
                        } => ctx.handle_push_pcm(stream_id, data),
                        ExclusiveCommand::EndStream { stream_id } => {
                            ctx.handle_end_stream(stream_id)
                        }
                        ExclusiveCommand::HoldForSeek { stream_id } => {
                            ctx.handle_hold_for_seek(stream_id)
                        }
                        ExclusiveCommand::ResetForSeek {
                            stream_id,
                            gen_id,
                            start_secs,
                        } => ctx.handle_reset_for_seek(event_tx, stream_id, gen_id, start_secs),
                        ExclusiveCommand::SeekFailed { stream_id, gen_id } => {
                            ctx.handle_seek_failed(event_tx, stream_id, gen_id)
                        }
                        ExclusiveCommand::DecodeFailed {
                            stream_id,
                            error,
                            cause,
                        } => ctx.handle_decode_failed(event_tx, stream_id, error, cause),
                        ExclusiveCommand::StartupFailed {
                            stream_id,
                            error,
                            cause,
                        } => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                        ExclusiveCommand::ReleaseDevice => {
                            ctx.release_device(&mut device);
                        }
                        ExclusiveCommand::Shutdown => {
                            ctx.stop_stream();
                            return Ok(());
                        }
                    }
                    stall.lap(handler);
                }

                if ctx.state != RenderState::Playing {
                    // This `continue` skips the whole loop body: a seek waiting on a state
                    // change leaves no trace at any of the checkpoints below.
                    if idle_it.is_multiple_of(100) {
                        crate::vprintln3!(
                            "{TAG} diag: render parked it={idle_it} state={:?}",
                            ctx.state
                        );
                    }
                    idle_it += 1;
                    continue;
                }
                idle_it = 0;

                // Before the clock starts the device asks for nothing; poll briefly to
                // build the cushion. Once running it asks each period (capped).
                if let Some(stream) = &mut ctx.stream {
                    let timeout_ms = if ctx.client_started {
                        EVENT_WAIT_RUNNING_MS
                    } else {
                        EVENT_WAIT_PRIMING_MS
                    };
                    stream.wait(timeout_ms);
                }

                let mut start_clock_now = false;
                if let Some(stream) = &mut ctx.stream {
                    let available = match stream.free_frames() {
                        Ok(n) => n,
                        Err(failure) => {
                            // A broken stream may still be live: stop it before leaving.
                            if matches!(failure, EndpointFailure::Broken(_)) {
                                ctx.stop_stream();
                            }
                            return Err(failure.into());
                        }
                    };

                    if available == 0 {
                        // The other early exit that hides the cushion check: with the clock
                        // stopped nothing drains the endpoint, and this can persist.
                        if zero_it.is_multiple_of(100) {
                            crate::vprintln3!(
                                "{TAG} diag: endpoint full it={zero_it} clock_started={}",
                                ctx.client_started
                            );
                        }
                        zero_it += 1;
                        continue;
                    }
                    zero_it = 0;

                    let src_bytes_per_sample = (ctx.pcm_src_bps / 8) as usize;
                    let src_bytes_per_frame = src_bytes_per_sample * ctx.pcm_channels as usize;
                    let layout = stream.layout();
                    let dst_bytes_per_frame = layout.bytes_per_sample() * ctx.pcm_channels as usize;

                    // Post-format-change resync silence: hold the endpoint at zero while the
                    // DAC PLL relocks at the new rate. Emits silence without consuming pcm_data,
                    // delaying the track head rather than dropping it.
                    if ctx.post_start_silence_remaining > 0 {
                        stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                        ctx.endpoint_dirty = true;
                        ctx.post_start_silence_remaining = ctx
                            .post_start_silence_remaining
                            .saturating_sub(available as u32);
                        if !ctx.client_started {
                            // Pre-roll is in the endpoint; starting the clock plays it out and
                            // frees space for the next silence buffer (a device needs one
                            // written before it starts).
                            timed_endpoint("start (resync silence)", || stream.start());
                            ctx.client_started = true;
                        }
                        continue;
                    }

                    // Nothing plays or completes before the answer. A stopped clock is silent.
                    if ctx.seek_held {
                        if ctx.client_started {
                            stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                            ctx.endpoint_dirty = true;
                        }
                        continue;
                    }

                    let remaining_src_bytes = ctx.pcm_data.len().saturating_sub(ctx.write_cursor);
                    let remaining_frames = remaining_src_bytes
                        .checked_div(src_bytes_per_frame)
                        .unwrap_or(0);

                    // Cushion: hold the deferred start until half a second is buffered (or
                    // the stream ends). A fresh start just accumulates; a mid-stream
                    // underrun feeds the still-running stream silence below.
                    let buffering = ctx.pending_start
                        && !ctx.stream_ended
                        && remaining_frames < ctx.pcm_sample_rate as usize / 2;
                    if ctx.pending_start && !buffering {
                        ctx.pending_start = false;
                        // Which of the two refills this was: a seek that kept the clock
                        // running never starts anything.
                        crate::vprintln!(
                            "{TAG} cushion filled after {buf_it} passes: {remaining_frames} frames ({:.0}ms), {}{}",
                            remaining_frames as f64 * 1000.0 / ctx.pcm_sample_rate.max(1) as f64,
                            if ctx.client_started {
                                "clock already running"
                            } else {
                                "clock starting"
                            },
                            if ctx.stream_ended {
                                " (stream ended)"
                            } else {
                                ""
                            }
                        );
                        buf_it = 0;
                    }

                    if !diag_done && ctx.client_started {
                        let gap = diag_last.elapsed().as_millis();
                        diag_last = Instant::now();
                        if diag_it > 0 {
                            diag_max_gap = diag_max_gap.max(gap);
                            // Late = >1.5x the 20ms device period (a wake that
                            // risks an endpoint underrun). Scale this with the
                            // device period if it changes.
                            if gap > 30 {
                                diag_late += 1;
                            }
                        }
                        if buffering {
                            diag_s += 1;
                        } else if remaining_frames == 0 {
                            diag_u += 1;
                        } else if remaining_frames < available {
                            diag_p += 1;
                            diag_min_rem = diag_min_rem.min(remaining_frames);
                        } else {
                            diag_f += 1;
                            diag_min_rem = diag_min_rem.min(remaining_frames);
                        }
                        diag_it += 1;
                        if diag_it >= 150 {
                            diag_done = true;
                            crate::vprintln3!(
                                "{TAG} diag: startup {diag_it}it: silence={diag_s} underrun_empty={diag_u} underrun_partial={diag_p} full={diag_f} max_gap={diag_max_gap}ms late(>30ms)={diag_late} min_rem_frames={diag_min_rem}"
                            );
                        }
                    }

                    // Clock not running yet: accumulate the cushion without writing
                    // to the endpoint; the real-write path below pre-fills + starts.
                    if !ctx.client_started && (buffering || remaining_frames == 0) {
                        // Every 20th pass. The loop spins on a 5ms timeout here; logging
                        // each one would bury the capture it is meant to explain.
                        if buf_it.is_multiple_of(20) {
                            crate::vprintln3!(
                                "{TAG} diag: buffering it={buf_it} remaining={remaining_frames} frames"
                            );
                        }
                        buf_it += 1;
                        if ctx.stream_ended && remaining_frames == 0 {
                            // Stream ended before any audio decoded: complete now.
                            let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                                stream_id: ctx.current_stream_id,
                                secs: ctx.pcm_duration,
                            });
                            match ctx.current_stream_id {
                                Some(stream_id) => {
                                    let _ = event_tx.send(ExclusiveEvent::Completed(stream_id));
                                }
                                // Every path into `Playing` sets the id and every reset of it
                                // sets `Idle`, so this is a broken invariant rather than a case
                                // to fold: an unnamed completion would be charged to whichever
                                // stream is current when it lands.
                                None => {
                                    crate::verr!("{TAG} completion while Playing with no stream id")
                                }
                            }
                            ctx.stop_stream();
                            ctx.current_stream_id = None;
                            ctx.stream_ended = true;
                            ctx.state = RenderState::Idle;
                        }
                        continue;
                    }

                    if remaining_frames == 0 || buffering {
                        // A mid-stream underrun (no PCM, stream not ended): re-arm
                        // the start cushion. The next refill rebuilds a buffer
                        // before resuming, preventing a repeated stutter.
                        if remaining_frames == 0 && !ctx.stream_ended {
                            ctx.pending_start = true;
                        }
                        stream.write(&ctx.silence_buf[..available * dst_bytes_per_frame])?;
                        ctx.endpoint_dirty = true;
                        // The running-clock refill counts too: without this the cushion line
                        // reports a count only the stopped-clock path ever measured.
                        buf_it += 1;

                        if buffering || !ctx.stream_ended {
                            continue;
                        }

                        let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                            stream_id: ctx.current_stream_id,
                            secs: ctx.pcm_duration,
                        });
                        match ctx.current_stream_id {
                            Some(stream_id) => {
                                let _ = event_tx.send(ExclusiveEvent::Completed(stream_id));
                            }
                            // Same broken invariant as the drained-early branch above: loud,
                            // never folded onto whichever stream happens to be current.
                            None => {
                                crate::verr!("{TAG} completion while Playing with no stream id")
                            }
                        }

                        stream.play_out();
                        ctx.stop_stream();
                        ctx.client_started = false;
                        ctx.current_stream_id = None;
                        ctx.stream_ended = true;
                        ctx.state = RenderState::Idle;
                        continue;
                    }

                    let frames_to_write = available.min(remaining_frames);
                    let src_chunk_size = frames_to_write * src_bytes_per_frame;
                    let src_chunk =
                        &ctx.pcm_data[ctx.write_cursor..ctx.write_cursor + src_chunk_size];

                    // Live digital gain (exclusive bypasses the OS mixer), times the adopted
                    // track's loudness factor. At 1.0 the passthrough fast path stays bit-perfect.
                    let g = f32::from_bits(gain.load(Relaxed))
                        * ctx.track_gains.factor(normalization.mode());

                    let write_slice: &[u8] = if layout.is_source(ctx.pcm_src_bps) && g >= 1.0 {
                        src_chunk
                    } else {
                        convert_pcm_frame(src_chunk, ctx.pcm_src_bps, layout, g, &mut ctx.scratch);
                        &ctx.scratch
                    };

                    if !diag_logged {
                        diag_logged = true;
                        let (mut mn, mut mx) = (i16::MAX, i16::MIN);
                        if layout == PcmLayout::Int16 {
                            for s in write_slice.as_chunks::<2>().0 {
                                let v = i16::from_le_bytes(*s);
                                mn = mn.min(v);
                                mx = mx.max(v);
                            }
                        }
                        let head: Vec<String> = write_slice
                            .iter()
                            .take(8)
                            .map(|b| format!("{b:02x}"))
                            .collect();
                        crate::vprintln3!(
                            "{TAG} diag: write src_bps={} dst={layout:?} gain={:.3} i16[{mn} {mx}] bytes=[{}]",
                            ctx.pcm_src_bps,
                            g,
                            head.join(" "),
                        );
                    }

                    // Split the pass around the endpoint write, the one call here that
                    // reaches the driver: charged to a whole pass it would be one more
                    // unattributed span.
                    stall.lap("pass up to write");
                    stream.write(write_slice)?;
                    // Set even on a dropped packet: whether frames landed is unknown, and a missed
                    // flush plays a stale tail where a needless one only costs time.
                    ctx.endpoint_dirty = true;
                    stall.lap("write");

                    ctx.write_cursor += src_chunk_size;
                    ctx.frames_played += frames_to_write as u64;
                    ctx.consumed.fetch_add(src_chunk_size as u64, Relaxed);

                    if !ctx.client_started {
                        // First real buffer is now loaded -> start the clock once
                        // the stream borrow is released (after this if-let).
                        start_clock_now = true;
                    }

                    if ctx.last_time_report.elapsed().as_millis() >= 200 {
                        let _ = event_tx.send(ExclusiveEvent::TimeUpdate {
                            stream_id: ctx.current_stream_id,
                            secs: ctx.reported_position_secs(),
                        });
                        ctx.last_time_report = Instant::now();
                    }
                }

                if start_clock_now {
                    // The endpoint is pre-filled. Start the clock, then reset the diag
                    // timer, keeping the first gap on steady-state, not the cushion poll.
                    if let Some(stream) = &mut ctx.stream {
                        timed_endpoint("start (clock)", || stream.start());
                    }
                    stall.lap("pass after write");
                    ctx.client_started = true;
                    diag_last = Instant::now();
                }
            }

            RenderState::Paused => {
                // Nothing is written during a pause: without this check the loss would show at the
                // next Play, after TIDAL has seen a list without the device. It runs by the time
                // elapsed, not on a quiet channel, which a decoder filling the cushion keeps busy.
                if looked.elapsed() >= PAUSED_CHECK {
                    looked = Instant::now();
                    if let Some(stream) = &mut ctx.stream {
                        stream.check()?;
                    }
                    stall.lap("check");
                }
                // Not measured, like the Idle arm: a paused render waits on a user action.
                stall.park();
                let cmd = cmd_rx.recv_timeout(PAUSED_CHECK);
                stall.arm();
                let handler = match &cmd {
                    Ok(c) => c.label(),
                    Err(RecvTimeoutError::Timeout) => "wait",
                    Err(RecvTimeoutError::Disconnected) => "disconnect",
                };
                match cmd {
                    Err(RecvTimeoutError::Timeout) => {}
                    Ok(ExclusiveCommand::Play { stream_id }) => {
                        // Falls through on the latched branch, like the Playing arm's Pause:
                        // an early exit would leave the probe's span open.
                        ctx.apply_play(event_tx, stream_id)
                    }
                    Ok(ExclusiveCommand::Pause { stream_id }) => {
                        ctx.apply_pause(event_tx, stream_id)
                    }
                    Ok(ExclusiveCommand::StartStream(start)) => {
                        ctx.handle_start_stream(&mut device, event_tx, start)?;
                    }
                    Ok(ExclusiveCommand::PushPcm {
                        stream_id,
                        pcm_data: data,
                    }) => ctx.handle_push_pcm(stream_id, data),
                    Ok(ExclusiveCommand::EndStream { stream_id }) => {
                        ctx.handle_end_stream(stream_id)
                    }
                    Ok(ExclusiveCommand::HoldForSeek { stream_id }) => {
                        ctx.handle_hold_for_seek(stream_id)
                    }
                    Ok(ExclusiveCommand::ResetForSeek {
                        stream_id,
                        gen_id,
                        start_secs,
                    }) => ctx.handle_reset_for_seek(event_tx, stream_id, gen_id, start_secs),
                    Ok(ExclusiveCommand::SeekFailed { stream_id, gen_id }) => {
                        ctx.handle_seek_failed(event_tx, stream_id, gen_id)
                    }
                    Ok(ExclusiveCommand::DecodeFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_decode_failed(event_tx, stream_id, error, cause),
                    Ok(ExclusiveCommand::StartupFailed {
                        stream_id,
                        error,
                        cause,
                    }) => ctx.handle_startup_failed(event_tx, stream_id, error, cause),
                    Ok(ExclusiveCommand::ReleaseDevice) => {
                        ctx.release_device(&mut device);
                    }
                    Ok(ExclusiveCommand::Shutdown) | Err(RecvTimeoutError::Disconnected) => {
                        ctx.stop_stream();
                        return Ok(());
                    }
                }
                stall.lap(handler);
            }
        }
    }

    Ok(())
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/exclusive/render/thread.rs"]
mod tests;
