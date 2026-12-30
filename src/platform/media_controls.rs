use cef::*;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use souvlaki::{MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, PlatformConfig};

use crate::player::PlaybackState;

mod pacing;

use pacing::{Next, Out, Pacing};

/// The most of one field the OS is handed: the page chooses these strings, and the Windows call's
/// cost on the UI thread grows with their length. A title is far shorter.
const FIELD_MAX_BYTES: usize = 4096;

/// souvlaki 0.9.3's MPRIS thread takes one event per loop turn from an unbounded queue, and each
/// turn can wait up to 1 s for D-Bus traffic (`controls.rs`, `run_service`). Events sent faster
/// pile up in the queue. Recheck on a souvlaki bump. Elsewhere the call is direct.
#[cfg(target_os = "linux")]
const GAP: Duration = Duration::from_millis(1010);
#[cfg(not(target_os = "linux"))]
const GAP: Duration = Duration::ZERO;

/// True while a delayed send is posted. Kept outside `OsMediaControls`: a task that finds the
/// controls taken out must still clear it, or every later offer would wait for a send that never
/// comes.
static ARMED: AtomicBool = AtomicBool::new(false);

/// The metadata as offered to the OS, each field cut to `FIELD_MAX_BYTES`.
#[derive(Debug, PartialEq)]
struct Announced {
    title: String,
    artist: String,
    album: String,
    cover_url: Option<String>,
    duration: Option<Duration>,
}

impl Announced {
    /// Cut before any comparison: two titles differing only past the cut are one announcement.
    /// A cover URL that is too long is dropped instead; a truncated URL would name a different
    /// resource.
    fn bounded(
        title: &str,
        artist: &str,
        album: &str,
        cover_url: Option<&str>,
        duration: Option<Duration>,
    ) -> Self {
        let cut = |text: &str| text[..text.floor_char_boundary(FIELD_MAX_BYTES)].to_owned();
        Self {
            title: cut(title),
            artist: cut(artist),
            album: cut(album),
            cover_url: cover_url
                .filter(|url| url.len() <= FIELD_MAX_BYTES)
                .map(str::to_owned),
            duration,
        }
    }
}

/// The state the OS shows for a player state, and its name in the log.
fn os_playback(state: PlaybackState) -> (MediaPlayback, &'static str) {
    match state {
        PlaybackState::Active | PlaybackState::Seeking | PlaybackState::Idle => {
            (MediaPlayback::Playing { progress: None }, "Playing")
        }
        PlaybackState::Paused | PlaybackState::Ready => {
            (MediaPlayback::Paused { progress: None }, "Paused")
        }
        PlaybackState::Stopped | PlaybackState::Completed => (MediaPlayback::Stopped, "Stopped"),
    }
}

pub(crate) struct OsMediaControls {
    controls: MediaControls,
    /// Skips what the OS already holds and spaces the calls by `GAP`. Guarded here, the one place
    /// that knows what the OS holds: the page re-announces a track on every reference change, and
    /// the flush's measured-duration settle and the Connect receiver announce on their own.
    pacing: Pacing,
}

impl OsMediaControls {
    pub fn new(hwnd: Option<*mut std::ffi::c_void>) -> Option<Self> {
        crate::vprintln!("[MEDIA]  Initializing OS media controls...");
        crate::vprintln!("[MEDIA]  HWND = {hwnd:?}");

        let config = PlatformConfig {
            dbus_name: "tidalunar",
            display_name: "TidaLunar",
            hwnd,
        };

        let mut controls = match MediaControls::new(config) {
            Ok(c) => {
                crate::vprintln!("[MEDIA]  MediaControls::new() OK");
                c
            }
            Err(e) => {
                crate::vprintln!("[MEDIA]  MediaControls::new() FAILED: {e}");
                return None;
            }
        };

        match controls.attach(handle_media_event) {
            Ok(()) => crate::vprintln!("[MEDIA]  attach() OK - buttons enabled, type=Music"),
            Err(e) => {
                crate::vprintln!("[MEDIA]  attach() FAILED: {e}");
                return None;
            }
        }

        match controls.set_metadata(MediaMetadata {
            title: Some("TidaLunar"),
            artist: Some(""),
            album: None,
            cover_url: None,
            duration: None,
        }) {
            Ok(()) => crate::vprintln!("[MEDIA]  Initial metadata set OK (title=\"TidaLunar\")"),
            Err(e) => crate::vprintln!("[MEDIA]  Initial metadata FAILED: {e}"),
        }

        let paused = MediaPlayback::Paused { progress: None };
        let landed = match controls.set_playback(paused.clone()) {
            Ok(()) => {
                crate::vprintln!("[MEDIA]  Initial playback state set OK (Paused)");
                Some(paused)
            }
            Err(e) => {
                crate::vprintln!("[MEDIA]  Initial playback state FAILED: {e}");
                None
            }
        };

        crate::vprintln!("[MEDIA]  Initialization complete");
        // The placeholder title is deliberately not recorded: it is not a track, and leaving the
        // memo empty means the first real announcement always reaches the OS.
        let mut pacing = Pacing::new(GAP);
        pacing.primed(Instant::now(), landed);
        Some(Self { controls, pacing })
    }

    fn shows_playing(&self) -> bool {
        matches!(self.pacing.shown(), Some(MediaPlayback::Playing { .. }))
    }

    pub fn set_playback(&mut self, state: PlaybackState) {
        let (playback, label) = os_playback(state);
        if !self.pacing.offer_playback(playback) {
            crate::vprintln3!("[MEDIA]  set_playback: {label} unchanged, skipped");
            return;
        }
        crate::vprintln2!(
            "[MEDIA]  set_playback offered: {} -> {label}",
            state.as_str()
        );
        self.pump();
    }

    pub fn set_metadata(
        &mut self,
        title: &str,
        artist: &str,
        album: &str,
        cover_url: Option<&str>,
        duration_secs: Option<f64>,
    ) {
        // The normalised duration is compared: two lengths this filter drops are one announcement.
        let duration = duration_secs
            .filter(|d| d.is_finite() && *d > 0.0)
            .map(Duration::from_secs_f64);
        let announced = Announced::bounded(title, artist, album, cover_url, duration);
        if !self.pacing.offer_metadata(announced) {
            crate::vprintln3!("[MEDIA]  set_metadata: unchanged, skipped");
            return;
        }
        self.pump();
    }

    /// Sends what is due. While a delayed send is posted, offers only update what it will send.
    fn pump(&mut self) {
        if ARMED.load(Ordering::Relaxed) {
            return;
        }
        loop {
            match self.pacing.next(Instant::now()) {
                Next::Idle => return,
                Next::WaitFor(delay) => {
                    arm(delay);
                    return;
                }
                Next::Send(out) => {
                    let landed = self.send(&out);
                    self.pacing.sent(out, landed, Instant::now());
                }
            }
        }
    }

    fn send(&mut self, out: &Out) -> bool {
        let outcome = match out {
            Out::Metadata(announced) => {
                crate::vprintln!(
                    "[MEDIA]  set_metadata: title=\"{}\", artist=\"{}\", album=\"{}\", cover={:?}, duration={:?}",
                    announced.title,
                    announced.artist,
                    announced.album,
                    announced.cover_url,
                    announced.duration
                );
                self.controls.set_metadata(MediaMetadata {
                    title: Some(&announced.title),
                    artist: Some(&announced.artist),
                    album: (!announced.album.is_empty()).then_some(announced.album.as_str()),
                    cover_url: announced.cover_url.as_deref(),
                    duration: announced.duration,
                })
            }
            Out::Playback(playback) => {
                crate::vprintln!("[MEDIA]  set_playback: {playback:?}");
                self.controls.set_playback(playback.clone())
            }
        };
        match outcome {
            Ok(()) => {
                crate::vprintln!("[MEDIA]  OS announcement OK");
                true
            }
            Err(e) => {
                crate::vprintln!("[MEDIA]  OS announcement FAILED: {e}");
                false
            }
        }
    }
}

/// Posts the send due after `delay`. Marked armed only once CEF took the task: a refused post
/// would otherwise hold every later offer.
fn arm(delay: Duration) {
    let delay_ms = i64::try_from(delay.as_micros().div_ceil(1000)).unwrap_or(i64::MAX);
    let mut task = PaceTask::new(0);
    if post_delayed_task(ThreadId::UI, Some(&mut task), delay_ms) != 0 {
        ARMED.store(true, Ordering::Relaxed);
    }
}

wrap_task! {
    struct PaceTask {
        _p: u8,
    }
    impl Task {
        fn execute(&self) {
            ARMED.store(false, Ordering::Relaxed);
            crate::app_state::with_media_controls(OsMediaControls::pump);
        }
    }
}

/// The subset of media-key actions the app reacts to. Resolved from a
/// `MediaControlEvent` on souvlaki's callback thread, then carried to the CEF
/// UI thread where the work is actually performed.
#[derive(Clone, Copy)]
enum MediaAction {
    Play,
    Pause,
    Toggle,
    Next,
    Prev,
    Stop,
}

fn handle_media_event(event: MediaControlEvent) {
    // souvlaki invokes this on its own SMTC (Windows) / MPRIS (Linux) thread. Only the action
    // is resolved here; the CEF UI thread runs it.
    let action = match event {
        MediaControlEvent::Play => MediaAction::Play,
        MediaControlEvent::Pause => MediaAction::Pause,
        MediaControlEvent::Toggle => MediaAction::Toggle,
        MediaControlEvent::Next => MediaAction::Next,
        MediaControlEvent::Previous => MediaAction::Prev,
        MediaControlEvent::Stop => MediaAction::Stop,
        _ => return,
    };
    let mut task = MediaEventTask::new(action);
    post_task(ThreadId::UI, Some(&mut task));
}

wrap_task! {
    struct MediaEventTask {
        action: MediaAction,
    }
    impl Task {
        fn execute(&self) {
            dispatch_media_event(self.action);
        }
    }
}

fn dispatch_media_event(action: MediaAction) {
    match action {
        MediaAction::Play => {
            crate::vprintln!("[MEDIA]  Play");
            crate::app_state::eval_js(super::js_actions::PLAY);
        }
        MediaAction::Pause => {
            crate::vprintln!("[MEDIA]  Pause");
            crate::app_state::eval_js(super::js_actions::PLAY_PAUSE);
        }
        MediaAction::Toggle => {
            // MPRIS `PlayPause` starts a stopped player: what the desktop was shown decides.
            let mut playing = true;
            crate::app_state::with_media_controls(|controls| playing = controls.shows_playing());
            crate::vprintln!("[MEDIA]  Play/Pause (shown playing: {playing})");
            crate::app_state::eval_js(super::js_actions::play_pause_from(playing));
        }
        MediaAction::Next => {
            crate::vprintln!("[MEDIA]  Next");
            crate::app_state::eval_js(super::js_actions::PLAY_NEXT);
        }
        MediaAction::Prev => {
            crate::vprintln!("[MEDIA]  Previous");
            crate::app_state::eval_js(super::js_actions::PLAY_PREV);
        }
        MediaAction::Stop => {
            crate::vprintln!("[MEDIA]  Stop");
            crate::app_state::with_state(|state| {
                let _ = state.player.stop(crate::player::StopScope::Playing);
            });
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/platform/media_controls.rs"]
mod tests;
