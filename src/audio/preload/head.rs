//! How much of a track must have arrived before it can be probed, and a load's wait for that much.

use crate::player::buffer::HeadStatus;
use crate::util::fmt::format_bytes;

/// Enough of the head that a probe cannot reach for bytes that have not arrived: `arm_crossfade`
/// probes on the PLAYER thread, where a read that waits costs up to thirty seconds of frozen
/// transport. The load path's own measured figure, and not sized to a whole fade: a larger
/// "safety" margin threw away heads that were nearly there (188 KB arriving where 256 KB was
/// demanded), and arming waits for what its fade needs anyway.
pub(super) const HEAD_TARGET_BYTES: u64 = 64 * 1024;
/// Generous on purpose, and nothing waits on it: this runs in its own task, seconds
/// before any fade needs the bytes. Two seconds came from the load path, where a
/// listener IS waiting to hear audio; the governor's gate can hold the head longer.
pub(super) const HEAD_WAIT_TIMEOUT_MS: u64 = 8000;

/// Wait until an adopted buffer holds enough to be probed, and report whether it got there.
///
/// Awaited HERE, in the async load task, for the reason `stage_streaming` waits in its own:
/// **never on the player thread**. That thread probes with a BLOCKING read, and handed a buffer
/// whose head has not arrived it parks for up to thirty seconds with the transport frozen: no
/// time updates, no seek, no pause. `peek_data` guards `arm_crossfade` against exactly this;
/// the load path is the other consumer, and it had no guard at all.
///
/// Waiting rather than refusing, because a refusal sends the load down the ordinary path and
/// opens a SECOND download of bytes already arriving. Only the handover to the player thread
/// waits: the adoption still happens the instant the record is taken.
///
/// That trade buys nothing once bytes can no longer come, so `HeadStatus::Ended` refuses at
/// once rather than spending the deadline in silence with the outgoing track already stopped.
/// `still_wanted` is the caller's own claim: a wait nobody is waiting for ends here.
pub async fn head_has_landed(
    buffer: &crate::player::buffer::RamBuffer,
    still_wanted: impl Fn() -> bool,
) -> bool {
    let head_target = HEAD_TARGET_BYTES.min(buffer.total_len());
    let deadline =
        std::time::Instant::now() + std::time::Duration::from_millis(HEAD_WAIT_TIMEOUT_MS);
    loop {
        match buffer.head_status(head_target) {
            HeadStatus::Landed => return true,
            // Named rather than folded into the timeout log below: four of the six failure
            // sites report at `LOGS=3` and two report nothing; this is where a listener
            // losing a preload to a dead download can see why.
            HeadStatus::Ended(Some(cause)) => {
                crate::vprintln!(
                    "[PRELOAD] Adopted download died at {} of {}: {cause}",
                    format_bytes(buffer.written()),
                    format_bytes(head_target)
                );
                return false;
            }
            HeadStatus::Ended(None) => {
                crate::vprintln!(
                    "[PRELOAD] Adopted download ended short, {} of {}",
                    format_bytes(buffer.written()),
                    format_bytes(head_target)
                );
                return false;
            }
            HeadStatus::Filling => {}
        }
        if !still_wanted() {
            return false;
        }
        let left = deadline.saturating_duration_since(std::time::Instant::now());
        if left.is_zero() {
            crate::vprintln!(
                "[PRELOAD] Head never landed for this load ({} of {})",
                format_bytes(buffer.written()),
                format_bytes(head_target)
            );
            return false;
        }
        let _ = tokio::time::timeout(left, buffer.notified()).await;
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/audio/preload/head.rs"]
mod tests;
