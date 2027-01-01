//! The reading side: what symphonia pulls from the buffer, and the wait when a byte is missing.

use super::{NO_JUMP, RamBuffer, ReadStop};
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::atomic::Ordering::{Relaxed, Release};
use std::time::Duration;
use symphonia::core::io::MediaSource;

/// When the read cursor is slightly ahead of the frontier, wait for the sequential
/// download to catch up instead of triggering a new Range restart. At the
/// governed download rate this lookahead arrives in well under a restart's
/// TTFB; keep it small enough that waiting never loses to restarting.
const SEEK_LOOKAHEAD: u64 = 32 * 1024; // 32 KB

impl Read for RamBuffer {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Liveness is judged here rather than in the download task, because this is the only
        // side that knows anyone is HARMED: the writer goes quiet for reasons that are entirely
        // correct (parked after a partial EOF, or held back by the governor), and a clock on its
        // idleness cannot tell those from a dead server. Counted locally, a starved reader never
        // leaving this call. Six cycles, the floor being the download's own retry budget: eight
        // reconnects backing off 250ms x attempt sums to 9s before the writer reports it itself.
        const STALL_CYCLES: u32 = 6;
        let mut starved_cycles: u32 = 0;
        let mut asked_again = false;

        if self.scan.load(Relaxed) {
            let jump = self.jump.swap(NO_JUMP, Relaxed);
            if jump != NO_JUMP {
                self.cursor = jump;
            }
        }
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());

        loop {
            // Neither stop below may report `Interrupted`: symphonia's `read_buf_exact`
            // retries that kind without limit, and both flags here are latched; every
            // retry returns at once and spins the decode thread at full CPU inside
            // `next_packet`. Whoever joins that thread (`cancel_crossfade` does, on the
            // sequential control thread) then never gets it back.
            if inner.cancelled {
                return Err(io::Error::other(ReadStop::StreamCancelled));
            }

            // Retired reader (e.g. a stale exclusive stream after a mode switch):
            // bail without disturbing the shared state the live reader depends on.
            if let Some(ref c) = self.reader_cancel
                && c.load(Relaxed)
            {
                return Err(io::Error::other(ReadStop::ReaderRetired));
            }

            if let Some(held) = inner.bytes_at(self.cursor) {
                let n = held.len().min(buf.len());
                buf[..n].copy_from_slice(&held[..n]);
                self.cursor += n as u64;
                self.shared.read_cursor.store(self.cursor, Relaxed);
                self.shared.stalled.store(false, Relaxed);
                return Ok(n);
            }

            // Held bytes are served above, even from a dead download. Past them, the error's kind
            // tells the decoder a lost connection (`ConnectionAborted`) from an unusable source
            // (`InvalidData`).
            if let Some((cause, ref err)) = inner.error {
                return Err(io::Error::new(cause.kind(), err.clone()));
            }

            let (grow_start, grow_end) = inner.growing();

            // EOF: download finished and cursor is at or past end. The window kept aside can
            // reach the end of the track while the stream still asks for another place.
            let past_aside = inner.aside.is_some() && self.cursor >= inner.total_len;
            if past_aside || inner.finished && self.cursor >= grow_end {
                self.shared.stalled.store(false, Relaxed);
                return Ok(0);
            }

            if self.scan.load(Relaxed) {
                return Err(io::Error::other(ReadStop::Unheld));
            }

            // Ahead of the reopening below: a read cut here asks for nothing, and an end cleared
            // with no restart asked for would never come back.
            let asked = self.shared.seek_asked.load(Relaxed);
            if self.reader_cancel.is_some()
                && self.shared.demuxing.load(Relaxed)
                && asked.wrapping_sub(self.shared.seek_taken.load(Relaxed)) as i32 > 0
            {
                self.shared.stalled.store(false, Relaxed);
                return Err(io::Error::other(ReadStop::SeekPending));
            }

            // A window reached EOF and the cursor sits in the hole between the head and that
            // window. Clear finished to allow restart.
            if inner.finished && self.cursor < grow_start {
                crate::vprintln!(
                    "[BUFFER] Reopen: cursor={} < window={} (partial EOF). Requesting restart.",
                    self.cursor,
                    grow_start
                );
                inner.finished = false;
            }

            // Data not available - determine action:
            //   cursor in the hole before the window -> Range restart
            //   cursor > grow_end + SEEK_LOOKAHEAD -> too far ahead, Range restart
            //   cursor <= grow_end + SEEK_LOOKAHEAD -> wait for download to catch up
            if !inner.finished {
                let needs_restart =
                    self.cursor < grow_start || self.cursor > grow_end + SEEK_LOOKAHEAD;

                if needs_restart {
                    let is_forward = self.cursor > grow_end;
                    let head_end = inner.head_end();
                    // Just past the head with a window elsewhere: a window here would leave a
                    // hole nothing refills. The head resumes and the file can still be cached.
                    let restart_pos = if inner.window.is_some()
                        && self.cursor > head_end
                        && self.cursor - head_end <= SEEK_LOOKAHEAD
                    {
                        head_end
                    } else {
                        self.cursor
                    };

                    // A request can hang on a line that works: it is asked for once more, and that
                    // one runs to its own end, which is how a lost host is noticed.
                    let hung = starved_cycles == 1 && !asked_again;
                    let new =
                        hung || inner.restart_target.or(inner.restart_taken) != Some(restart_pos);

                    // Fires on every read-miss -> reveals the Range-restart storm cadence.
                    crate::vprintln3!(
                        "[BUFFER] read-miss {} | cursor={} head={} grow={}..{} target={:?} new={}",
                        if is_forward { "forward" } else { "backward" },
                        self.cursor,
                        head_end,
                        grow_start,
                        grow_end,
                        inner.restart_target,
                        new,
                    );

                    if new {
                        asked_again |= hung;
                        crate::vprintln!(
                            "[BUFFER] Restart: {} | cursor={} head={} grow={}..{} at={} gap={}KB",
                            if is_forward { "forward" } else { "backward" },
                            self.cursor,
                            head_end,
                            grow_start,
                            grow_end,
                            restart_pos,
                            if self.cursor > grow_end {
                                (self.cursor - grow_end) / 1024
                            } else {
                                (grow_start - self.cursor) / 1024
                            }
                        );
                        inner.restart_target = Some(restart_pos);
                        drop(inner);
                        self.shared.async_notify.notify_one();
                        // This reader is about to wait on a refetch from a cold offset, what
                        // the boosted rate exists for; asking here rather than at the seek
                        // keeps it to the restarts that actually lack bytes.
                        if let Some(governor) = &self.shared.download.governor {
                            governor.buffer_progress().request_seek_boost();
                        }
                        inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                        // The lock was free meanwhile: a stop or an end may have landed.
                        continue;
                    }
                }
            }

            // Wait for data or state change (5s timeout to avoid deadlock)
            self.shared
                .decoder_waits
                .store(self.reader_cancel.is_some(), Relaxed);
            // Last, and paired with the load in `waiter`: whoever sees it knows who is parked.
            self.shared.stalled.store(true, Release);
            let cursor_at_park = self.cursor;
            let (guard, wait_res) = self
                .shared
                .cvar
                .wait_timeout(inner, Duration::from_secs(5))
                .unwrap_or_else(|e| e.into_inner());
            inner = guard;
            // A decoder waits out a download still asking: the download ends that wait.
            if inner.retrying && self.reader_cancel.is_some() {
                starved_cycles = 0;
            } else if wait_res.timed_out() {
                // Waited the full timeout with no progress: genuine starvation.
                starved_cycles += 1;
                let (grow_start, grow_end) = inner.growing();
                crate::vprintln3!(
                    "[BUFFER] STARVED: 5s timeout at cursor={cursor_at_park} | head={} grow={grow_start}..{grow_end} finished={} target={:?}",
                    inner.head_end(),
                    inner.finished,
                    inner.restart_target,
                );
                if starved_cycles >= STALL_CYCLES {
                    // Only this reader is told. Setting `error` or `cancelled` would outlive the
                    // stall: three paths in `device/` respawn a decoder on this same buffer,
                    // two of them without consulting `is_reusable()`; a shared flag would turn
                    // an ordinary device switch into a dead track. Leaving `Inner` untouched lets
                    // a later respawn read on normally if the writer was alive after all.
                    crate::verr!(
                        "[BUFFER] Starved {}s at cursor={cursor_at_park}, giving up on this read",
                        starved_cycles * 5
                    );
                    return Err(io::Error::new(
                        io::ErrorKind::TimedOut,
                        "no data from the download for 30s",
                    ));
                }
            }
        }
    }
}

impl Seek for RamBuffer {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        let total_len = {
            let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            inner.total_len
        };

        let new_pos = match pos {
            SeekFrom::Start(offset) => offset as i64,
            SeekFrom::End(offset) => total_len as i64 + offset,
            SeekFrom::Current(offset) => self.cursor as i64 + offset,
        };

        if new_pos < 0 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to negative position",
            ));
        }

        let new_pos = new_pos as u64;
        if new_pos > total_len {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("seek beyond total length: {} > {}", new_pos, total_len),
            ));
        }

        let old_cursor = self.cursor;
        self.cursor = new_pos;
        self.shared.read_cursor.store(new_pos, Relaxed);
        {
            let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
            let (grow_start, grow_end) = inner.growing();
            crate::vprintln3!(
                "[BUFFER] Seek: cursor {old_cursor} -> {new_pos} | head={} grow={grow_start}..{grow_end} total={total_len}",
                inner.head_end(),
            );
        }
        Ok(new_pos)
    }
}

impl MediaSource for RamBuffer {
    fn is_seekable(&self) -> bool {
        !self.scan.load(Relaxed)
    }

    fn byte_len(&self) -> Option<u64> {
        // None skips symphonia's `probe_trailing` (gated on `byte_len().is_some()`), whose
        // EOF-then-0 seeks would discard the streaming pre-buffer and trigger wasted Range
        // restarts. FLAC duration comes from STREAMINFO and seek(End) uses `total_len`.
        None
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/buffer/read.rs"]
mod tests;
