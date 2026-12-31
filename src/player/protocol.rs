use crate::player::{LoadRequest, StopOwners, Volume};
use crate::state::{AudioFetchError, TrackInfo};
use crate::util::latest_slot::LatestSlot;

#[derive(Debug, serde::Serialize, Clone)]
pub struct AudioDevice {
    #[serde(rename = "controllableVolume")]
    pub controllable_volume: bool,
    pub id: String,
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub r#type: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackState {
    Ready,
    Active,
    Paused,
    Stopped,
    Seeking,
    Idle,
    Completed,
}

impl PlaybackState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ready => "ready",
            Self::Active => "active",
            Self::Paused => "paused",
            Self::Stopped => "stopped",
            Self::Seeking => "seeking",
            Self::Idle => "idle",
            Self::Completed => "completed",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
// A variant marked `expect(dead_code)` is built only by the exclusive and ASIO backends.
pub enum DeviceErrorKind {
    NotFound,
    FormatNotSupported,
    ExclusiveModeNotAllowed,
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    ExclusiveInitFailed,
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    ExclusiveFormatUnsupported,
    Locked,
    Disconnected,
    Unknown,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    AsioDriverNotFound,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    AsioFormatUnsupported,
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    AsioInitFailed,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    AsioRateUnsupported,
    /// The backend thread itself stopped without saying so. Every typed failure below
    /// reports before exiting; a PANIC produces no error value at all, and no hook turns
    /// one into anything. Left unnoticed it stranded two threads: the render thread, and
    /// the decoder parked against a `consumed` counter only that thread advances.
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    ExclusiveBackendDied,
    #[cfg_attr(not(target_os = "windows"), expect(dead_code))]
    AsioBackendDied,
}

impl DeviceErrorKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "devicenotfound",
            Self::FormatNotSupported => "deviceformatnotsupported",
            Self::ExclusiveModeNotAllowed => "deviceexclusivemodenotallowed",
            Self::ExclusiveInitFailed => "deviceexclusiveinitfailed",
            Self::ExclusiveFormatUnsupported => "deviceexclusiveformatunsupported",
            Self::Locked => "devicelocked",
            Self::Disconnected => "devicedisconnected",
            Self::Unknown => "deviceunknownerror",
            Self::AsioDriverNotFound => "deviceasiodrivernotfound",
            Self::AsioFormatUnsupported => "deviceasioformatunsupported",
            Self::AsioInitFailed => "deviceasioinitfailed",
            Self::AsioRateUnsupported => "deviceasiorateunsupported",
            Self::ExclusiveBackendDied => "deviceexclusivebackenddied",
            Self::AsioBackendDied => "deviceasiobackenddied",
        }
    }
}

/// `mediaerror` codes the SDK recognizes (its `mediaErrorCodeMap`); any other
/// string degrades to `errorCode: undefined` on the SDK side. Typed: a site
/// cannot invent an off-contract code. `file_checksum_mismatch` has no producer here.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MediaErrorCode {
    /// NPO01 - the source couldn't be fetched (HTTP failure, missing segment).
    NoSuchFile,
    /// NPO03 - the source was fetched but can't be read (probe/decode failure).
    UnreadableFile,
    /// No answer from the host. Sent only for a page's load, which the page asks for again once the
    /// network is back: the SDK never hears this code.
    NoConnection,
}

impl MediaErrorCode {
    /// What a request that brought no usable response leaves its load with.
    pub fn of_fetch(e: &AudioFetchError) -> Self {
        if e.is_final() {
            Self::NoSuchFile
        } else {
            Self::NoConnection
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoSuchFile => "no_such_file",
            Self::UnreadableFile => "unreadable_file",
            Self::NoConnection => "no_connection",
        }
    }
}

/// The audio output backend a `player.devices.set` selects. The three modes are
/// mutually exclusive (a radio choice), and a single enum replaces the former
/// `(exclusive, asio)` boolean pair, which could encode the invalid both-true
/// state. `Asio` is Windows-only (its toggle is win32-only), and macOS only ever plays `Shared`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputMode {
    /// Shared output through the OS mixer.
    Shared,
    /// The device itself, through WASAPI or ALSA: bypasses the OS mixer.
    Exclusive,
    /// ASIO driver output: bypasses the OS mixer.
    Asio,
}

/// Last `MediaFormat` emitted for the committed track (shared-path probe only;
/// ASIO/exclusive loads don't emit one). Re-emitted on a same-track re-assert
/// leaving the renderer's nulled per-load format snapshot filled.
#[derive(Debug, Clone, Copy)]
pub struct MediaFormatSnapshot {
    pub codec: &'static str,
    /// The rate stored in the file.
    pub sample_rate: u32,
    /// The rate the output stream is running at, which is what the listener hears. It
    /// differs from `sample_rate` whenever the decoder conformed the track, and the
    /// badge lied about that for as long as only the file's rate was reported.
    pub output_sample_rate: u32,
    pub bit_depth: Option<u32>,
    pub channels: u16,
    pub bytes: u64,
}

impl MediaFormatSnapshot {
    pub fn to_event(self) -> PlayerEvent {
        PlayerEvent::MediaFormat {
            codec: self.codec,
            sample_rate: self.sample_rate,
            output_sample_rate: self.output_sample_rate,
            bit_depth: self.bit_depth,
            channels: self.channels,
            bytes: self.bytes,
        }
    }
}

/// The native player's version as the page is told it: the app's, the player being built into it.
/// The renderer config and `PlayerEvent::Version` both carry this one.
pub(crate) const NATIVE_PLAYER_VERSION: &str = env!("CARGO_PKG_VERSION");

#[derive(Debug, Clone)]
pub enum PlayerEvent {
    TimeUpdate(f64, u32),
    /// Where a load opens, announced before its backend reports a position. The page's alone:
    /// the SDK holds the position its load() was given until that load resolves.
    StartPosition(f64, u32),
    /// Seconds, the load's event generation, and the id of the track the length was
    /// measured on. The id travels with the measurement because the only shared slot that
    /// names a track is rewritten by whichever load announces itself first, which is not
    /// the one being measured. `None` when the load carried no id, and a measurement that
    /// names no track is published under none.
    Duration(f64, u32, Option<String>),
    /// `Duration` of the track still held while a newer load is on its way. It tells the page what
    /// Rust plays; the SDK would take it for the newer load's length.
    #[cfg_attr(target_os = "macos", expect(dead_code))]
    HeldDuration(f64, u32, Option<String>),
    StateChange(PlaybackState, u32),
    /// A crossfade finished and the incoming track is now the current one. Means
    /// the same as `StateChange(Completed, seq)` to every consumer EXCEPT the
    /// auto-load, which must not start a track that is already playing.
    ///
    /// The load's event generation, and the id of the track promoted. The id travels for the
    /// same reason `Duration` carries one: a consumer that only learns "something was promoted"
    /// infers WHAT from its own bookkeeping, leaving the length measured in the same breath
    /// nothing to be judged against. `None` when the load carried no id.
    CrossfadePromoted(u32, Option<String>),
    /// A Play after a stop had no track to resume and no source to reload. Only the page is told.
    PlayUnanswered,
    /// A Play on a track the controller stopped: the receiver alone is told, to load it again.
    PlayAbandoned {
        load_gen: u32,
    },
    AudioDevices(Vec<AudioDevice>),
    DeviceError(DeviceErrorKind),
    MediaFormat {
        codec: &'static str,
        sample_rate: u32,
        output_sample_rate: u32,
        bit_depth: Option<u32>,
        channels: u16,
        bytes: u64,
    },
    Version(&'static str),
    /// `seq` is the event generation of the load that failed, as every other per-load event
    /// carries one: a failure that does not name its load is charged to whichever load is
    /// current when it is read.
    ///
    /// `product_id` names the track that failed to load, when the failure is the load's own (the
    /// fetch or the probe, before the track played) and the load carried one. The renderer
    /// refuses a track it loaded itself on that name alone: the SDK does not know such a track.
    /// `None` for a failure of a track already playing, which the renderer leaves to the SDK.
    ///
    /// `cause` is the device failure that ended the track, reported just before as `DeviceError`:
    /// the renderer words its refusal after it. `None` when the track itself failed.
    MediaError {
        error: String,
        code: MediaErrorCode,
        seq: u32,
        product_id: Option<String>,
        cause: Option<DeviceErrorKind>,
    },
    /// Bytes stopped arriving for thirty seconds and the track cannot go on. Stops the player and
    /// never touches the cache: the file was fine, the connection was not. `announced`: the load's
    /// length reached the page and the SDK's load() resolved, leaving the SDK to report the loss.
    NetworkLost {
        seq: u32,
        announced: bool,
    },
    /// Re-arm a retained source into the shared pipeline: flush.rs reloads `track`
    /// at the generation snapshot (skipped if a newer load/stop superseded it),
    /// seeks to `position` (None = start), and auto-plays per `play`. Emitted on a
    /// no-pipeline play or when leaving exclusive mode.
    ReplayRequest {
        track: TrackInfo,
        expected_gen: u32,
        position: Option<f64>,
        play: bool,
    },
    /// The Windows mixer moved or muted the app's session; `level` is a percentage.
    #[cfg_attr(all(not(target_os = "windows"), not(test)), expect(dead_code))]
    VolumeSync {
        level: f64,
        muted: bool,
    },
}

/// The page's latest requests about outputs, read by the player thread when the matching command
/// is handled. A flood of requests leaves one command queued, and the thread acts on the newest.
#[derive(Default)]
pub(super) struct DeviceRequests {
    pub(super) list: LatestSlot<()>,
    pub(super) choice: LatestSlot<(String, OutputMode)>,
}

pub(super) enum PlayerCommand {
    Load {
        request: LoadRequest,
        auto_play: bool,
    },
    /// A load for `generation` has begun; the thread marks it in-flight.
    LoadStarted {
        generation: u32,
    },
    /// A load for `generation` ended (delivered/failed/dropped); the thread
    /// clears its in-flight marker and any play deferred on it.
    LoadSettled {
        generation: u32,
    },
    Play,
    /// A same-track re-assert from `Player::load`'s idempotent branch. Resumes
    /// if the track was playing when the pause-retain stop happened
    /// (`resume_on_reassert`) or if the load carried the user's play-intent
    /// (`want_play`); a user-paused re-assert with no intent stays paused.
    ReassertResume {
        want_play: bool,
        /// This load's own id for the committed track, the freshest there is. `None` leaves the
        /// id the thread already holds alone: a re-assert refreshes, it does not erase.
        product_id: Option<String>,
        /// The canonical track this re-assert was minted for, which the branch that mints it
        /// has already matched against the committed one. Carried because the match happened
        /// on the caller's thread and can be stale by the time this is handled.
        track_id: String,
        /// The generation current when that load was read, minting none: a replay of the page's
        /// track expects it; a stop, a release or a newer load minted after it still wins.
        read_gen: u32,
    },
    Pause,
    /// The event seq the stop minted, and whose music its `stopped` closes and who owns after.
    Stop(u32, StopOwners),
    /// Free the track and its output device now, with no `MediaError` or `Completed`: either
    /// makes TIDAL skip the track. Carries the event seq a stop mints, and its owners as a stop.
    Release(u32, StopOwners),
    /// The page that loaded the track just stopped is gone (`StopScope::orphans`): until a load
    /// names a track again, the retained one is nobody's to resume.
    Orphan,
    /// The controller stopped its track: until the next load, or the cast handing the player
    /// back, no Play resumes it here.
    Abandon,
    Seek(f64),
    SetVolume(Volume),
    /// The page asked for the device list: `DeviceRequests::list` says whether it still wants one.
    GetAudioDevices,
    /// The OS added, removed or activated an output: the page gets the fresh list unasked.
    DevicesChanged,
    /// The output default moved: a lost default's reopen retries and the volume sync follows the
    /// default. No list goes out here; a device arriving or leaving reports itself through
    /// `DevicesChanged`.
    #[cfg(target_os = "windows")]
    DefaultOutputChanged,
    /// The page chose an output: `DeviceRequests::choice` holds the newest choice.
    SetAudioDevice,
    /// A load failed before reaching the pipeline: report the error, then settle
    /// the SDK's `load()` with `Duration(0.0, seq)` - its `mediaduration` await
    /// has no timeout: a mediaerror alone hangs it forever. Dropped when
    /// `load_gen` is superseded (a stale failure must not settle a newer load).
    LoadFailed {
        error: String,
        code: MediaErrorCode,
        seq: u32,
        load_gen: u32,
        /// The failed load's own id, never the thread's current one: this fires before
        /// `handle_load` ran, which leaves the thread still committed to the previous track.
        product_id: Option<String>,
    },
    #[cfg(target_os = "windows")]
    SetVolumeSync(bool),
    /// Crossfade overlap in seconds, zero for off. The switch and the slider
    /// collapse into one number here: every downstream check already reads zero
    /// as "no fade".
    SetCrossfadeSecs(u8),
}

#[cfg(test)]
#[path = "../../tests/unit/player/protocol.rs"]
mod tests;
