//! The writing side: what the download puts in the buffer, and what it learns from the reader.

use super::{DownloadFailure, DownloadOwner, RamBufferWriter, Window};
use crate::audio::bandwidth::GovernorHandle;
use std::sync::atomic::Ordering::{Acquire, Relaxed};
use tokio_util::sync::CancellationToken;

/// Who waits on a download's next byte, which decides how long it may stay away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waiter {
    Nobody,
    /// A load or a staging, which has to be able to fail.
    Loader,
    /// A decoder out of audio with the listener waiting on it.
    Listener,
}

impl RamBufferWriter {
    /// Write decrypted data to the buffer. Returns true if data was accepted,
    /// false if discarded due to a pending restart.
    pub fn write_counted(&self, data: &[u8]) -> bool {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        // Discard writes if a restart is pending (stale data from old range)
        if inner.restart_target.is_some() {
            return false;
        }
        inner.aside = None;
        let abs_written = match inner.window.as_mut() {
            Some(window) => {
                window.data.extend_from_slice(data);
                window.end()
            }
            None => {
                inner.data.extend_from_slice(data);
                inner.data.len() as u64
            }
        };
        self.shared.written.store(abs_written, Relaxed);
        self.shared.cvar.notify_all();
        self.shared.async_notify.notify_one();
        true
    }

    /// Park the completed ciphertext staging file for the cache writer. Called
    /// once, at EOF - never on the per-chunk path.
    pub fn set_ciphertext(&self, staged: tempfile::NamedTempFile, len: u64) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.ciphertext = Some((staged, len));
    }

    pub fn finish(&self) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.finished = true;
        // Still set after the end, it would leave a reader of a hole waiting for ever.
        inner.retrying = false;
        self.shared.cvar.notify_all();
        self.shared.async_notify.notify_one();
    }

    /// End the download on a failure. `cause` decides what the listener is told: it
    /// answers "is the connection gone", never "how bad does this look".
    pub fn finish_with_error(&self, cause: DownloadFailure, msg: String) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.error = Some((cause, msg));
        inner.finished = true;
        self.shared.cvar.notify_all();
        self.shared.async_notify.notify_one();
    }

    pub fn is_cancelled(&self) -> bool {
        self.shared.cancelled_atomic.load(Relaxed)
    }

    /// Who the bytes being written belong to right now. Read per chunk and per reconnect
    /// rather than captured at spawn: adoption changes the answer mid-download, and the
    /// two decisions that follow from it (which bucket pays, which url reconnects) have
    /// to change with it.
    pub fn owner(&self) -> DownloadOwner {
        DownloadOwner::from_bits(self.shared.download.owner.load(Relaxed))
    }

    /// Who waits on the next byte. A staging has to be able to fail: a load refuses a failed one,
    /// but would adopt a stuck one. A paused or stopped listener waits on nothing, however long
    /// their decoder has been parked.
    pub fn waiter(&self) -> Waiter {
        if self.owner() == DownloadOwner::Preload {
            Waiter::Loader
        } else if !self.shared.stalled.load(Acquire) {
            Waiter::Nobody
        } else if !self.shared.decoder_waits.load(Relaxed) || self.shared.cast_owned() {
            Waiter::Loader
        } else if self.governor.buffer_progress().is_playback_active() {
            Waiter::Listener
        } else {
            Waiter::Nobody
        }
    }

    pub fn set_retrying(&self, retrying: bool) {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.retrying = retrying;
    }

    /// The governor every chunk of this download waits on, whichever owner it has.
    pub fn governor(&self) -> &GovernorHandle {
        &self.governor
    }

    /// The token stopping this download, for the task filling the buffer to be raced
    /// against it from the outside.
    pub fn cancel_token(&self) -> CancellationToken {
        self.shared.download.cancel.clone()
    }

    /// Take the pending restart target (if any). Returns the absolute byte offset
    /// where the download should resume.
    pub fn take_restart_target(&self) -> Option<u64> {
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let target = inner.restart_target.take();
        inner.restart_taken = target.or(inner.restart_taken);
        target
    }

    /// Point the buffer at a new Range request starting at `new_offset`. True when that stream
    /// continues the head (from its end, or from 0 over a server that ignored the Range), false
    /// when it fills a window past it, which drops the previous window and keeps the head.
    pub fn reset_for_range(&self, new_offset: u64) -> bool {
        self.point_at(new_offset, true)
    }

    /// The same for a request that got no answer: the previous window is kept aside.
    pub fn await_range(&self, new_offset: u64) -> bool {
        self.point_at(new_offset, false)
    }

    fn point_at(&self, new_offset: u64, answered: bool) -> bool {
        let mut guard = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        let inner = &mut *guard;
        let continues_head = new_offset <= inner.head_end();
        crate::vprintln3!(
            "[BUFFER] point_at: {} -> {new_offset} | head={}KB continues_head={continues_head}",
            inner.growing().1,
            inner.data.len() / 1024,
        );
        let mut data = Vec::new();
        match inner.window.take() {
            Some(last) if answered => data = last.data,
            Some(last) if !last.data.is_empty() => inner.aside = Some(last),
            _ => {}
        }
        if answered {
            inner.aside = None;
        }
        if continues_head {
            inner.data.truncate(new_offset as usize);
        } else {
            data.clear();
            inner.window = Some(Window {
                base: new_offset,
                data,
            });
        }
        inner.finished = false;
        inner.error = None;
        inner.restart_taken = None;
        self.shared.written.store(new_offset, Relaxed);
        self.shared.cvar.notify_all();
        continues_head
    }

    /// Wait for a restart request or cancellation (async).
    pub async fn wait_for_restart_or_cancel(&self) {
        loop {
            {
                let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
                if inner.restart_target.is_some() || inner.cancelled {
                    return;
                }
            }
            self.shared.async_notify.notified().await;
        }
    }

    /// Check if a restart is pending without consuming it.
    pub fn has_restart_pending(&self) -> bool {
        let inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        inner.restart_target.is_some()
    }
}

impl Drop for RamBufferWriter {
    fn drop(&mut self) {
        // If the download ended without finishing (cancelled mid-stream, an error
        // path that returned, or a panic), retire the buffer; a reader blocked at
        // the frontier bails instead of hanging. No-op once finished.
        let mut inner = self.shared.inner.lock().unwrap_or_else(|e| e.into_inner());
        if !inner.finished {
            inner.cancelled = true;
            self.shared.cancelled_atomic.store(true, Relaxed);
            self.shared.cvar.notify_all();
            self.shared.async_notify.notify_one();
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/player/buffer/write.rs"]
mod tests;
