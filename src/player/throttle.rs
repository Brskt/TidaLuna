//! Decode-thread back-pressure shared by the exclusive-WASAPI and ASIO decode
//! loops (the shared-mode path blocks on its bounded ring instead).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering::Relaxed};
use std::sync::mpsc;
use std::time::Duration;

use crate::player::seek_request::{PendingSeek, SeekRequest};

/// Decode-ahead target, in seconds of audio. Each backend scales it into its
/// own unit (ASIO counts interleaved samples, exclusive counts bytes).
pub(crate) const DECODE_AHEAD_SECS: u64 = 2;

/// How the throttle let the decode loop go.
#[derive(Debug)]
pub(crate) enum Throttled {
    Cancelled,
    Proceed,
    /// A seek arrived during the wait: the loop owes it an attempt.
    Seek(SeekRequest),
}

/// Park the decode thread (5ms poll) while more than `throttle_hi` of audio
/// is in flight: `sent` is the decoder's own total, `consumed` the monotone
/// counter the consumer credits as audio leaves its buffers (played or
/// discarded). The delta stays honest while the consumer is stuck opening
/// the device: a cold-started decoder parks after one target's worth
/// instead of decoding the whole track into the command channel. Escapes:
/// cancel, drain, or a seek on `seek_rx`, handed back as `Seek`. A pending
/// live seek skips the wait (it must reach the buffer-flushing seek handler),
/// a retried failed initial seek does not (it re-arms every iteration).
pub(crate) fn throttle_decode_ahead(
    sent: u64,
    consumed: &AtomicU64,
    throttle_hi: u64,
    cancel: &AtomicBool,
    seek_rx: &mpsc::Receiver<SeekRequest>,
    pending: &PendingSeek,
) -> Throttled {
    if pending.throttles() && sent.saturating_sub(consumed.load(Relaxed)) > throttle_hi {
        while !cancel.load(Relaxed) && sent.saturating_sub(consumed.load(Relaxed)) > throttle_hi {
            if let Ok(request) = seek_rx.try_recv() {
                return if cancel.load(Relaxed) {
                    Throttled::Cancelled
                } else {
                    Throttled::Seek(request)
                };
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
    if cancel.load(Relaxed) {
        Throttled::Cancelled
    } else {
        Throttled::Proceed
    }
}

#[cfg(test)]
#[path = "../../tests/unit/player/throttle.rs"]
mod tests;
