//! The session in progress: whether plugin code may run under it, and what its end releases.

use super::{AppState, IpcCallback, PageUser, Ticket};

/// What a session that has just ended, or a page that signed out, was still holding, for the
/// caller to settle outside the lock: an `eval_js` reaches the renderer and a parked callback
/// answers an IPC request, and neither belongs under the state mutex.
#[derive(Default)]
pub(crate) struct EndedSession {
    /// The plugins the ended session had live in the page.
    pub(crate) loaded: Vec<(String, u64)>,
    /// The load requests it parked, to be answered rather than left hanging across the
    /// logout/login transition.
    pub(crate) waiters: Vec<(Ticket, IpcCallback)>,
}

impl AppState {
    /// End the session now in progress, and name everything it was still holding.
    ///
    /// One critical section, because the pieces only hold together taken at once. A load pass
    /// runs off the UI thread: retiring the plugins first and bumping after leaves a window
    /// where a pass registers too late for the sweep and reads the epoch too early to be
    /// stopped by it, so the injection lands in a session the user has left with nothing naming
    /// it. Clearing the token later leaves the matching window the other way, where
    /// `handle_jsrt_load_plugins` still sees a credential and starts a pass under the NEW epoch.
    pub(crate) fn end_session(&mut self) -> EndedSession {
        // Named and dropped in one call, rather than as each cleanup is dispatched: what
        // makes the bump below safe is that no entry survives it, and a retire interleaved
        // with an `eval_js` would hand the lock back between the two.
        let loaded = self.plugin_manager.retire_all_loaded();
        // A pass still running belongs to the session being cleared. Bumping stops it at its
        // next plugin and keeps its result from ever answering a request made from here on,
        // which would report the departed session's plugin set as the new one's.
        self.session_epoch = self.session_epoch.wrapping_add(1);
        // Left waiting by this session's pass: the next session's pass loads them itself.
        self.page.take_waiting();
        self.token_state = None;
        EndedSession {
            loaded,
            waiters: std::mem::take(&mut self.plugin_load_waiters),
        }
    }

    /// Whether a session the app knows is in progress. Plugin code runs only then
    /// (`Closed::NoSession` carries the reason).
    pub(crate) fn has_session(&self) -> bool {
        self.token_state.is_some()
    }

    /// The session and page plugin work started now belongs to.
    pub(crate) fn ticket(&self) -> Ticket {
        Ticket {
            epoch: self.session_epoch,
            page: self.page.generation(),
            signed_out: self.page.sign_outs(),
        }
    }

    /// Whether plugin code may run: a session the app knows, in a page that did not report its
    /// user gone. A signed-out page shows the sign-in screen even while Rust keeps the credential.
    pub(crate) fn session_for_plugins(&self) -> bool {
        self.has_session() && self.page.user() != PageUser::SignedOut
    }

    /// The document `doc` reported no user. Its plugins go and its parked requests are answered,
    /// in the section that moves the ticket: a pass registering between the two would run in a
    /// signed-out page. `None` when nothing changed: a clear from a document already gone, or a
    /// second one from this document. The session and the store are left as they are.
    pub(crate) fn page_signed_out(&mut self, doc: u64) -> Option<EndedSession> {
        if doc != self.page.generation() || !self.page.sign_out() {
            return None;
        }
        let loaded = self.plugin_manager.retire_all_loaded();
        self.page.take_waiting();
        Some(EndedSession {
            loaded,
            waiters: std::mem::take(&mut self.plugin_load_waiters),
        })
    }

    /// End the plugin loading of the page that is gone, returning the new page's generation. Its
    /// plugins died with the document, no unload owed; its parked requests go, or a pass for them
    /// would admit plugins before the new page's bundle asked. A running pass stops by itself.
    pub(crate) fn end_page_plugins(&mut self) -> u64 {
        self.plugin_manager.retire_all_loaded();
        self.plugin_load_waiters.clear();
        self.page.next()
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app_state/session.rs"]
mod tests;
