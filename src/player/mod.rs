#[cfg(target_os = "linux")]
mod alsa;
pub(crate) mod asio;
pub(crate) mod buffer;
pub(crate) mod cache;
pub(crate) mod crossfade;
pub(crate) mod dash;
mod declick;
mod device_watch;
// The decode loop the exclusive and ASIO engines share: compiled under test on every host, its
// fake-sink tests needing no device.
#[cfg(any(not(target_os = "macos"), test))]
mod decode_feed;
// The exclusive engine, compiled under test on every host: its tests play through a fake device.
#[cfg(any(not(target_os = "macos"), test))]
#[cfg_attr(target_os = "macos", expect(dead_code))]
mod exclusive;
pub(crate) mod ipc;
mod length;
// The DASH fixture also builds the downloads' remux input.
#[cfg(test)]
pub(crate) use length::dash_fixture;
mod load;
mod load_state;
pub(crate) mod normalization;
mod packet_failure;
mod protocol;
#[cfg(target_os = "linux")]
mod pulse;
mod resume;
mod rewindable;
// The seek state the shared bypass decode loop keeps, compiled wherever that loop is.
#[cfg(any(not(target_os = "macos"), test))]
mod seek_request;
mod source_format;
mod thread;
// Compiled under test too: the shared decode loop's tests run it on every host.
#[cfg(any(not(target_os = "macos"), test))]
mod throttle;
mod track_identity;
mod volume;
#[cfg(target_os = "windows")]
mod wasapi;

use crate::audio::bandwidth::GovernorHandle;
use load_state::mint_if;
#[cfg(not(target_os = "macos"))]
use std::sync::atomic::AtomicU32;
use std::sync::mpsc;
use tokio_util::sync::CancellationToken;
use volume::LevelStore;

use load::{CacheReadError, LoadRequest, read_cache_entry};
pub(crate) use load::{
    LoadIntent, LoadStart, ResumePolicy, SegmentListFault, SegmentUrls, cdn_cache_status,
    log_response_headers,
};
pub(crate) use load_state::{
    Continuation, LoadOrigin, OriginCell, StopOwners, StopScope, begin_load, begin_load_over,
    continue_load, current_gen, current_load, next_event_seq,
};
pub(crate) use protocol::{
    AudioDevice, DeviceErrorKind, MediaErrorCode, MediaFormatSnapshot, NATIVE_PLAYER_VERSION,
    OutputMode, PlaybackState, PlayerEvent,
};
use protocol::{DeviceRequests, PlayerCommand};
pub(crate) use track_identity::{
    canonical_track_id, refresh_retained_credential, refreshed_fetch_url,
};
pub(crate) use volume::{LevelReport, OutputLevel, Volume};

#[cfg(not(target_os = "macos"))]
static EXCLUSIVE_STREAM_SEQ: AtomicU32 = AtomicU32::new(0);
#[cfg(target_os = "windows")]
static ASIO_STREAM_SEQ: AtomicU32 = AtomicU32::new(0);

pub struct Player {
    cmd_tx: mpsc::Sender<PlayerCommand>,
    rt_handle: tokio::runtime::Handle,
    load_handle: std::sync::Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Current download's cancellation token; cancelled on a new load or stop.
    download_cancel: std::sync::Mutex<Option<CancellationToken>>,
    /// The track currently committed in the pipeline, or `None` when nothing is loaded. The player
    /// thread sets it in `handle_load` (commit time, alongside `current_track_id`) and clears it on
    /// every track-end path; `load` reads it on the IPC thread to resume a same-track re-assert
    /// instead of rebuilding. It tracks the *committed* track, not the *requested* one; a duplicate
    /// load racing a still-in-flight load of a different track cannot falsely match and resume a
    /// stale pipeline. stop() is pause-retain, and this survives a stop and the following play()
    /// resumes it in place.
    committed_track: std::sync::Arc<std::sync::Mutex<Option<track_identity::CommittedTrack>>>,
    /// Every level the output plays, recorded in the order it was set. An unmute restores from
    /// here, because this handle is the one place all writers pass through: the frontend's
    /// `player.volume`, a Connect receiver, and the OS mixer's reports.
    output_level: std::sync::Mutex<OutputLevel>,
    /// `None` without a settings database, as in unit tests: the level then lasts one launch.
    level_store: Option<LevelStore>,
    /// The one governor arbitrating this player's link between its playback and its preload.
    governor: GovernorHandle,
    /// The "Normalize volume" mode, shared with the thread and every output path.
    normalization: normalization::Normalization,
    /// Holds a sender to the thread. It drops with the player, and the thread still sees it go.
    device_watch: std::sync::Mutex<Option<device_watch::DeviceWatch>>,
    /// The page's latest device asks, shared with the thread.
    device_requests: std::sync::Arc<DeviceRequests>,
    /// The byte budget each load opens. A field, not the constant read in place, for a test
    /// to run a load against a small one.
    load_budget_bytes: u64,
    /// Set once `send_cmd` has logged the thread's death: it never comes back.
    death_logged: std::sync::atomic::AtomicBool,
}

pub(crate) use crate::util::fmt::{format_bytes, format_ms, short_id};

impl Player {
    #[cfg(test)]
    pub fn new<F>(callback: F, rt_handle: tokio::runtime::Handle) -> Self
    where
        F: Fn(PlayerEvent) + Send + 'static,
    {
        Self::tagged(move |event, _| callback(event), rt_handle)
    }

    /// A player whose callback is also told whose music each event is about: the owner the
    /// player thread held when it emitted the event, not the one current when it is handled.
    pub(crate) fn tagged<F>(callback: F, rt_handle: tokio::runtime::Handle) -> Self
    where
        F: Fn(PlayerEvent, LoadOrigin) + Send + 'static,
    {
        // `DB.get()` rather than `db()`, whose accessor panics when no actor was installed, which
        // is every unit test that builds a player.
        Self::build(callback, rt_handle, crate::state::DB.get().cloned())
    }

    #[cfg(test)]
    pub(crate) fn with_settings<F>(
        callback: F,
        rt_handle: tokio::runtime::Handle,
        settings: Option<crate::db::DbActor>,
    ) -> Self
    where
        F: Fn(PlayerEvent) + Send + 'static,
    {
        Self::build(move |event, _| callback(event), rt_handle, settings)
    }

    fn build<F>(
        callback: F,
        rt_handle: tokio::runtime::Handle,
        settings: Option<crate::db::DbActor>,
    ) -> Self
    where
        F: Fn(PlayerEvent, LoadOrigin) + Send + 'static,
    {
        let (cmd_tx, cmd_rx) = mpsc::channel::<PlayerCommand>();

        // The fallback is not invented: `load_volume_sync` answers `true` for a settings row that
        // does not exist yet, so a missing actor and a fresh install agree. Same trade
        // `PlayerThread::new` makes for `crossfade_secs`.
        #[cfg(target_os = "windows")]
        let volume_sync_enabled = settings
            .as_ref()
            .is_none_or(|db| db.call_settings(crate::settings::load_volume_sync));
        #[cfg(not(target_os = "windows"))]
        let volume_sync_enabled = true;

        #[cfg(target_os = "windows")]
        let synced_outputs = volume::SyncedOutputs::restored(settings.clone());

        let restored = settings
            .as_ref()
            .and_then(|db| db.call_settings(crate::settings::load_output_level))
            .map(|(volume, audible)| {
                OutputLevel::restored(Volume::from_percent(volume), Volume::from_percent(audible))
            });

        let committed_track = std::sync::Arc::new(std::sync::Mutex::new(
            None::<track_identity::CommittedTrack>,
        ));
        let thread_committed = committed_track.clone();
        let thread_level = restored.map(OutputLevel::volume);
        // On the runtime this player spawns its loads on, where the governor's task runs.
        let governor = {
            let _entered = rt_handle.enter();
            crate::audio::bandwidth::spawn_governor()
        };
        let thread_governor = governor.clone();
        let normalization = normalization::Normalization::default();
        let thread_normalization = normalization.clone();
        let event_owner = std::sync::Arc::new(OriginCell::new(LoadOrigin::Local));
        let thread_owner = event_owner.clone();
        let tag = move |event| callback(event, event_owner.get());
        let device_requests = std::sync::Arc::new(DeviceRequests::default());
        let thread_requests = device_requests.clone();
        std::thread::spawn(move || {
            let mut pt = thread::PlayerThread::new(
                cmd_rx,
                tag,
                volume_sync_enabled,
                thread_level,
                thread_committed,
                thread_governor,
                thread_normalization,
            );
            pt.share_event_owner(thread_owner);
            pt.share_device_requests(thread_requests);
            #[cfg(target_os = "windows")]
            pt.take_synced_outputs(synced_outputs);
            pt.run();
        });

        Self {
            cmd_tx,
            rt_handle,
            load_handle: std::sync::Mutex::new(None),
            download_cancel: std::sync::Mutex::new(None),
            committed_track,
            output_level: std::sync::Mutex::new(restored.unwrap_or(OutputLevel::START)),
            level_store: settings.map(|db| LevelStore { db }),
            governor,
            normalization,
            device_watch: std::sync::Mutex::new(None),
            device_requests,
            load_budget_bytes: crate::audio::download::LOAD_BYTE_BUDGET,
            death_logged: std::sync::atomic::AtomicBool::new(false),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_load_budget(mut self, bytes: u64) -> Self {
        self.load_budget_bytes = bytes;
        self
    }

    /// Hands the page a fresh device list whenever the OS adds, removes or activates an output.
    /// Started by the app only: a unit test's player registers nothing with the OS.
    pub(crate) fn start_device_watch(&self) {
        let tx = self.cmd_tx.clone();
        let signal: device_watch::Signal = std::sync::Arc::new(move |change| {
            let command = match change {
                device_watch::Change::Devices => PlayerCommand::DevicesChanged,
                #[cfg(target_os = "windows")]
                device_watch::Change::DefaultOutput => PlayerCommand::DefaultOutputChanged,
            };
            let _ = tx.send(command);
        });
        match device_watch::start(signal) {
            Ok(watch) => {
                *self.device_watch.lock().unwrap_or_else(|e| e.into_inner()) = Some(watch);
            }
            Err(reason) => {
                crate::verr!("[AUDIO]  Device list refreshes only when the page asks: {reason}");
            }
        }
    }

    /// The governor a preload staged for this player shares with its playback.
    pub fn governor(&self) -> &GovernorHandle {
        &self.governor
    }

    /// TIDAL's "Normalize volume" setting: the playing track follows it at its next buffer.
    pub(crate) fn set_normalization(&self, mode: normalization::NormalizationMode) {
        self.normalization.set(mode);
    }

    /// The thread is the only receiver and nothing restarts it: a refused send means this command
    /// and every later one is gone. Most callers have no reply channel and may drop the `Result`:
    /// the death is logged here, once per player and outside the error budget.
    fn send_cmd(&self, cmd: PlayerCommand) -> anyhow::Result<()> {
        if self.cmd_tx.send(cmd).is_ok() {
            return Ok(());
        }
        if !self
            .death_logged
            .swap(true, std::sync::atomic::Ordering::Relaxed)
        {
            crate::logging::vlog_err_once(format_args!(
                "[PLAYER] The player thread is dead: this command and every later one is dropped"
            ));
        }
        Err(anyhow::anyhow!("Player thread is dead"))
    }

    pub fn play(&self) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::Play)
    }

    pub fn pause(&self) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::Pause)
    }

    /// `scope` for the same reason the loads carry an origin: this bumps the generation too, and
    /// a preload staged after a controller stopped the speaker answers that controller's session.
    /// A scope that does not cover the music playing stops nothing.
    pub fn stop(&self, scope: StopScope) -> anyhow::Result<()> {
        // Pause-retain, not teardown: the in-flight load task and its download are
        // kept (the download rides its own download_cancel token, not the load
        // generation); a same-track re-assert resumes in place. The mint invalidates any
        // still-pending auto-play Load/ReplayRequest (rejected by handle_load's
        // stale-gate and the `continue_load` mint): playback cannot start after the stop;
        // it doesn't truncate the retained download, and a steady-state re-assert
        // resumes via Player::load, which bypasses both gates.
        let Some((minted, previous)) = mint_if(|_, owner| scope.claim(owner)) else {
            crate::vprintln!("[PLAYER] {scope:?} stop: not this scope's music, left playing");
            return Ok(());
        };
        let claimed = scope.claim(previous).unwrap_or(previous);
        let event_seq = next_event_seq();
        self.send_cmd(PlayerCommand::Stop(
            event_seq,
            StopOwners::of(previous, claimed, minted),
        ))?;
        if scope.orphans() {
            self.send_cmd(PlayerCommand::Orphan)?;
        }
        Ok(())
    }

    /// Free the track and its output device at once, for a clip the page plays through
    /// Chromium: a bypass backend would hold the device for its idle window. Mints as a local
    /// stop does, which bars any pending auto-play load from taking the device back.
    pub fn release(&self) -> anyhow::Result<()> {
        let (minted, previous) = begin_load_over(LoadOrigin::Local);
        // The track is gone from this moment: a same-track load read before the thread
        // dequeues the Release must not take the idempotent branch.
        *self
            .committed_track
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = None;
        self.send_cmd(PlayerCommand::Release(
            next_event_seq(),
            StopOwners::of(previous, LoadOrigin::Local, minted),
        ))
    }

    /// See [`PlayerCommand::Abandon`].
    pub fn abandon(&self) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::Abandon)
    }

    pub fn seek(&self, time: f64) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::Seek(time))
    }

    #[cfg(target_os = "windows")]
    pub fn set_volume_sync(&self, enabled: bool) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::SetVolumeSync(enabled))
    }

    pub fn set_crossfade_secs(&self, secs: u8) -> anyhow::Result<()> {
        self.send_cmd(PlayerCommand::SetCrossfadeSecs(secs))
    }

    /// Queues a list only when none is still owed: the one queued goes out after this ask and
    /// answers it too.
    pub fn get_audio_devices(&self) -> anyhow::Result<()> {
        if !self.device_requests.list.put(()) {
            return Ok(());
        }
        self.send_cmd(PlayerCommand::GetAudioDevices)
    }

    /// Queues a switch only when none is still owed: the one queued applies the newest choice.
    pub fn set_audio_device(&self, device_id: String, mode: OutputMode) -> anyhow::Result<()> {
        if !self.device_requests.choice.put((device_id, mode)) {
            return Ok(());
        }
        self.send_cmd(PlayerCommand::SetAudioDevice)
    }
}

#[cfg(test)]
#[path = "../../tests/unit/player/fixture.rs"]
mod fixture;

#[cfg(test)]
#[path = "../../tests/unit/player/heap_probe.rs"]
pub(crate) mod heap_probe;
