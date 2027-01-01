//! Pushing samples to the ring: all of them, or up to the command that interrupts the push.

use super::DecodeCommand;
use super::seek::SeekOutcome;
use crate::player::thread::seek_epoch::SeekEpoch;
use std::sync::atomic::{AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;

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

/// How a push of one buffer ended. `Paused` carries what the ring has not taken: neither the
/// pipeline nor the reader hands those samples back a second time; dropping them here
/// drops them for the track.
#[derive(Debug, Clone, PartialEq)]
pub(super) enum PushRun {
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
pub(super) fn push_until_settled(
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

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/decode/push.rs"]
mod tests;
