//! Calling a fade off, unless the callback has already finished it.

use crate::player::thread::PlayerThread;
use crate::player::thread::decode::DecodeCommand;
use crate::player::{MediaErrorCode, PlayerEvent};
use std::sync::atomic::Ordering::{Acquire, Relaxed};

/// Why the incoming decoder of a fade died. The two settle differently once the fade has
/// already promoted the track they describe; they travel apart instead of flattened into a
/// message: TIDAL reads any `MediaError` code as an unreadable file, which a stall is not.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(in crate::player::thread) enum IncomingFailure {
    NetworkStalled,
    Decode(String),
}

impl IncomingFailure {
    /// What the log line reporting the lost fade names as the cause.
    pub(in crate::player::thread) fn reason(&self) -> &str {
        match self {
            Self::NetworkStalled => "network stalled",
            Self::Decode(error) => error,
        }
    }
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    /// Drop the incoming track and detach it from the callback. The cleanup path for a
    /// listener changing their mind (a skip, a seek, a stop, a device switch) and for
    /// the OUTGOING decoder dying.
    ///
    /// Every caller here leaves good bytes staged, so a fade the callback already finished may
    /// simply promote and carry the caller's intent onto the track now playing. That is wrong
    /// when the INCOMING track is what failed, which
    /// `cancel_crossfade_after_incoming_failure` names.
    pub(in crate::player::thread) fn cancel_crossfade(&mut self) {
        self.tear_down_crossfade();
    }

    /// Cancel a fade because the incoming track's own decoder died, and report whether the
    /// player must now settle fatally.
    ///
    /// True means the callback had already swapped before the failure was drained: the track
    /// that just died is the one playing, behind a decode thread that has already returned.
    /// Nothing else would ever report it, so the failure is published here, through the same
    /// events an outgoing decoder's death publishes.
    #[must_use]
    pub(in crate::player::thread) fn cancel_crossfade_after_incoming_failure(
        &mut self,
        failure: IncomingFailure,
    ) -> bool {
        if !self.tear_down_crossfade() {
            return false;
        }
        match failure {
            IncomingFailure::NetworkStalled => {
                (self.callback)(PlayerEvent::NetworkLost {
                    seq: self.current_seq,
                    announced: self.duration_announced,
                });
            }
            IncomingFailure::Decode(error) => (self.callback)(PlayerEvent::MediaError {
                error,
                code: MediaErrorCode::UnreadableFile,
                seq: self.current_seq,
                product_id: None,
                cause: None,
            }),
        }
        // Left set, both arm a guard nothing can clear: the channel behind them is dead.
        self.set_committed_track(None);
        self.decode_cmd_tx = None;
        true
    }

    /// The teardown both cancellations share, reporting whether the fade was promoted
    /// instead of cancelled.
    ///
    /// A finished fade cannot be cancelled: the callback swapped its consumer, so retiring the
    /// incoming decoder would leave the device draining a ring nobody fills, with no watchdog
    /// behind it since the stall detector watches the healthy outgoing buffer.
    ///
    /// The verdict is taken under the offer guard, the one the callback swaps under. Read outside
    /// it, the callback could finish the fade between the read and the kill below, which would
    /// then retire the decoder feeding the ring just promoted. Only the read and the veto sit
    /// inside the guard; both joins run after it drops.
    fn tear_down_crossfade(&mut self) -> bool {
        let mut completed = None;
        let mut retracted = None;
        if let Some(xfade) = self.cpal_xfade.as_ref() {
            let mut attach = xfade.attach.lock().unwrap_or_else(|e| e.into_inner());
            completed = self.fresh_completion(xfade.done.load(Acquire));
            if completed.is_none() && self.pending_crossfade.is_some() {
                // Retract an offer the callback has not taken yet...
                retracted = attach.take();
                // ...and release one it already has. Two different states, two
                // signals: `attach == None` alone cannot say which.
                xfade.cancel.store(true, Relaxed);
            }
        }
        // Outside the guard: a retracted ring whose producer already died is freed here, and the
        // callback's `try_lock` must not meet that free.
        drop(retracted);
        if let Some(completed) = completed {
            self.adopt_completion(completed);
            return true;
        }
        let Some(mut state) = self.pending_crossfade.take() else {
            return false;
        };
        let _ = state.cmd_tx.send(DecodeCommand::Stop);
        state.reader_cancel.store(true, Relaxed);
        state.buffer.wake_readers();
        if let Some(handle) = state.handle.take() {
            let _ = handle.join();
        }
        crate::vprintln!("[XFADE] cancelled");
        false
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/player/thread/crossfade/cancel.rs"]
mod tests;
