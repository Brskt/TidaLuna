mod js;
mod message;
mod page;
mod session;
mod tokens;

use cef::*;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use crate::ui::nav::LoginProof;

pub(crate) use js::{
    emit_ipc_event, emit_ipc_event_with_args, emit_ipc_event_with_data, escape_js_line_terminators,
    eval_js, exec_js_on_frame, js_emit_call, js_emit_data, js_string_literal,
};
pub(crate) use message::{IpcCallback, IpcMessage, PendingQuery};
pub(crate) use page::{PagePhase, PageUser, PassStood, Ticket};
pub(crate) use session::EndedSession;
pub(crate) use tokens::{
    AppToken, GrantKind, PluginCredential, RefreshDuty, TokenCommit, TokenGrant, UserCommit,
};

/// A track length and the track it was measured on. The identity cannot be recovered
/// later: the current-metadata slot has already moved on to the next track.
pub(crate) struct MeasuredDuration {
    /// `None` when the payload named no track, and such a measurement matches nothing: a
    /// length is never lent to another track.
    pub(crate) track_id: Option<String>,
    pub(crate) secs: f64,
}

impl MeasuredDuration {
    /// Mints a measurement, holding the field above to what it claims: a blank id names no
    /// track. Every producer goes through here, and an ingress that skips its own normalizing
    /// still cannot mint an id equal to the next blank one.
    pub(crate) fn new(track_id: Option<String>, secs: f64) -> Self {
        Self {
            track_id: track_id
                .as_deref()
                .and_then(crate::util::metadata::trimmed_non_empty),
            secs,
        }
    }
}

pub(crate) struct AppState {
    pub(crate) player: Arc<crate::player::Player>,
    pub(crate) pending_time_update: Option<(f64, u32)>,
    pub(crate) pending_player_events: Vec<crate::bridge::PlayerBridgeEvent>,
    pub(crate) pending_misc_js: Vec<String>,
    pub(crate) browser: Option<Browser>,
    pub(crate) flush_scheduled: bool,
    pub(crate) media_controls: Option<crate::platform::media_controls::OsMediaControls>,
    pub(crate) media_duration: Option<MeasuredDuration>,
    pub(crate) plugin_manager: crate::plugins::PluginManager,
    pub(crate) token_state: Option<crate::platform::secure_store::StoredTokenState>,
    /// The app-level `client_credentials` token, kept apart from the user's generation: in memory
    /// only, never cleared, its nonce stable across renewals.
    pub(crate) app_token: Option<AppToken>,
    /// The sign-in return a code exchange must name to commit a sign-in.
    login_proof: Option<LoginProof>,
    /// Keyed by CEF's own per-query id, never by the `id` the caller sent. Three independent
    /// JS counters feed this map (`fetch.__seq` per plugin load, `@luna/lib`'s bundle-wide
    /// one, the early-runtime's page-global one) and all start at 1; a client-chosen key
    /// collides across plugins, across reloads of one plugin, and across channels.
    pub(crate) pending_ipc_callbacks: HashMap<i64, PendingQuery>,
    pub(crate) pending_window_save: Option<crate::settings::WindowSave>,
    /// The session's last bounds of a window neither maximized nor minimized.
    pub(crate) last_normal_window: Option<crate::settings::WindowState>,
    pub(crate) window_save_scheduled: bool,
    pub(crate) close_to_tray: bool,
    pub(crate) force_quit: bool,
    /// What the boot refresh owes the restored session, taken once by `trigger_if_needed`.
    pub(crate) refresh_duty: RefreshDuty,
    // Plugin-load requests parked behind a running pass, each tagged with the
    // session and page it was made under; answered when a pass of that same ticket settles.
    pub(crate) plugin_load_waiters: Vec<(Ticket, IpcCallback)>,
    // Set to the ticket of the load pass currently running off the UI thread. One at a time: two
    // concurrent passes inject every enabled plugin twice into the same frame, and only one of
    // the two can ever have its ready ack accepted.
    pub(crate) plugin_load_in_flight: Option<Ticket>,
    // Bumped on every session change, and on nothing else. Work started under an older epoch
    // describes a session the user has left: a plugin-load pass must answer nobody who asked
    // after the change, and a token minted before it must not be committed at all (in memory
    // or to disk) because `token_state` is the live authorization, not a draft.
    pub(crate) session_epoch: u64,
    // The main document now running, and what this page's plugins have done in it.
    pub(crate) page: PagePhase,
    // Set by the first plugin admitted in this process and never cleared: from then on any
    // script of the page may be a plugin's, and `plugin.migrate_base_url` refuses them all.
    pub(crate) plugin_code_admitted: bool,
    pub(crate) connect: Option<crate::connect::ConnectManager>,
}

/// What the slot becomes when a measurement arrives, stated without an `AppState` behind it.
///
/// An untagged measurement names no track: it can never satisfy `same_track`. Storing one
/// buys nothing and costs whichever tagged length a frame had yet to claim.
fn settle_recorded_duration(
    current: Option<MeasuredDuration>,
    measured: MeasuredDuration,
) -> Option<MeasuredDuration> {
    if measured.track_id.is_none() {
        return current;
    }
    Some(measured)
}

impl AppState {
    pub(crate) fn new(player: Arc<crate::player::Player>) -> Self {
        AppState {
            player,
            pending_time_update: None,
            pending_player_events: Vec::new(),
            pending_misc_js: Vec::new(),
            browser: None,
            flush_scheduled: false,
            media_controls: None,
            media_duration: None,
            plugin_manager: crate::plugins::PluginManager::new(),
            token_state: None,
            app_token: None,
            login_proof: None,
            pending_ipc_callbacks: HashMap::new(),
            pending_window_save: None,
            last_normal_window: None,
            window_save_scheduled: false,
            close_to_tray: false,
            force_quit: false,
            refresh_duty: RefreshDuty::Spent,
            plugin_load_waiters: Vec::new(),
            plugin_load_in_flight: None,
            session_epoch: 0,
            page: Default::default(),
            plugin_code_admitted: false,
            connect: Some(crate::connect::ConnectManager::new()),
        }
    }

    /// The one way `media_duration` is written, and it never empties: a payload that carries
    /// no length is not evidence that the last measured one was wrong.
    pub(crate) fn record_measured_duration(&mut self, measured: MeasuredDuration) {
        self.media_duration = settle_recorded_duration(self.media_duration.take(), measured);
    }

    /// End the music of the page that is gone, and the events it had queued for itself.
    pub(crate) fn end_page_music(&mut self) {
        end_page_music(
            &self.player,
            &mut self.pending_player_events,
            &mut self.pending_time_update,
        );
    }

    /// End all the music this host plays, once the page is gone.
    fn end_music_for_quit(&mut self) {
        end_music_for_quit(
            &self.player,
            &mut self.pending_player_events,
            &mut self.pending_time_update,
        );
    }
}

/// What the end of a page owes the music it was playing, stated without an `AppState` behind it.
///
/// Rust plays on its own thread; a page that dies does not take its music with it, and the
/// page that follows boots with nothing loaded: it could neither show the track nor stop it.
/// This host's own music only: a cast plays whether or not a page is loaded here. What was
/// queued describes the dead page's track, and a successor must not be told of it.
fn end_page_music(
    player: &crate::player::Player,
    pending_events: &mut Vec<crate::bridge::PlayerBridgeEvent>,
    pending_time: &mut Option<(f64, u32)>,
) {
    let _ = player.stop(crate::player::StopScope::OwnMusic);
    pending_events.clear();
    *pending_time = None;
}

/// A quit ends all the music this host plays, the page's and a cast's.
fn end_music_for_quit(
    player: &crate::player::Player,
    pending_events: &mut Vec<crate::bridge::PlayerBridgeEvent>,
    pending_time: &mut Option<(f64, u32)>,
) {
    end_page_music(player, pending_events, pending_time);
    let _ = player.stop(crate::player::StopScope::Cast);
}

pub(crate) static APP_STATE: std::sync::OnceLock<Mutex<AppState>> = std::sync::OnceLock::new();

/// Whether CEF's UI thread exists, letting a task posted to it still be taken.
///
/// Posting earlier is safe on its own. CEF finds no task runner and answers
/// false. It also logs a warning no embedder can configure, and CEF's own
/// internals skip that path for exactly that reason; the callers an OS event
/// or a Connect peer can reach before CEF is up ask here first, an outside quit request
/// asks `quit`'s own phase, and a posted Quit reads the answer. Every other
/// `post_task` sits inside a callback that already proves CEF runs.
static CONTEXT_READY: AtomicBool = AtomicBool::new(false);

/// Called once, from `on_context_initialized`.
pub(crate) fn mark_context_ready() {
    CONTEXT_READY.store(true, Ordering::Release);
}

pub(crate) fn context_ready() -> bool {
    CONTEXT_READY.load(Ordering::Acquire)
}

/// Bounds the exit, then ends the message loop, turning the single-instance channel away first:
/// a link accepted after the loop ends has no one left to show it. The page ends before the
/// loop closes the remaining windows; plugin work still running finds no ticket, writes nothing.
pub(crate) fn quit_loop() {
    crate::platform::quit::begin_winding();
    crate::state::NATIVE_HOSTS.close();
    with_state(|s| {
        s.end_music_for_quit();
        s.end_page_plugins();
    });
    crate::platform::app_lock::close_channel();
    quit_message_loop();
}

pub(crate) fn with_state<F, R>(f: F) -> Option<R>
where
    F: FnOnce(&mut AppState) -> R,
{
    APP_STATE.get().map(|s| {
        // Recover on poison instead of panicking: this lock is taken inside CEF
        // `extern "C"` callbacks, where a panic would be UB across the FFI boundary.
        let mut guard = s.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    })
}

/// Runs `f` on the OS media controls with no `AppState` lock held: their COM calls dispatch sent
/// messages, which may reach `with_state`. The controls leave the state for the call; `f` is
/// skipped, and the skip logged, when the state holds none, absent or out with another caller.
pub(crate) fn with_media_controls(
    f: impl FnOnce(&mut crate::platform::media_controls::OsMediaControls),
) {
    let Some(Some(mut controls)) = with_state(|state| state.media_controls.take()) else {
        crate::vprintln!("[MEDIA]  Media controls absent or in use, announcement skipped");
        return;
    };
    f(&mut controls);
    with_state(|state| state.media_controls = Some(controls));
}

pub(crate) fn toggle_devtools() {
    let browser = with_state(|state| state.browser.clone());
    if let Some(Some(browser)) = browser
        && let Some(host) = browser.host()
    {
        if host.has_dev_tools() == 1 {
            host.close_dev_tools();
        } else {
            host.show_dev_tools(None, None, None, None);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app_state.rs"]
mod tests;

#[cfg(test)]
#[path = "../../tests/unit/app_state/fixture.rs"]
mod fixture;
