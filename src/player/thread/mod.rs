#[cfg(target_os = "windows")]
mod bypass;
mod crossfade;
pub(super) mod decode;
mod device;
mod load;
pub(super) mod output;
mod playback;
mod seek_epoch;
mod transport;
mod volume;

use super::buffer::RamBuffer;
use super::resume::ResumeStore;
use super::track_identity::CommittedTrack;
use super::{MediaFormatSnapshot, PlayerCommand, PlayerEvent};
use output::CrossfadeLink;
use std::collections::VecDeque;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU8, AtomicU32, AtomicU64};
use std::sync::mpsc;
use std::time::Duration;

// Alone in its own group so this note stays attached to it: rustfmt sorts a contiguous run of
// imports and leaves a leading comment where it was. Gated like its uses: without the gate Linux
// reports it unused, and removing it breaks the Windows build.
#[cfg(any(target_os = "windows", test))]
use std::sync::atomic::Ordering::Relaxed;

#[cfg(target_os = "windows")]
use super::asio::host::AsioHandle;
#[cfg(target_os = "windows")]
use super::wasapi;
#[cfg(target_os = "windows")]
use wasapi::ExclusiveHandle;

/// How often the loop polls with nothing to do, and how long the played count must hold before
/// the drain check calls the ring empty: longer than a device buffer of the size cpal is asked for.
/// On the sound server, `OutputStream::held` can make that wait longer.
const IDLE_POLL: Duration = Duration::from_millis(250);

/// How long an exclusive device is held with nothing playing before other apps get it back. A
/// resume or a next track within it keeps the device (instant, no DAC pop).
#[cfg(target_os = "windows")]
const EXCLUSIVE_PAUSE_RELEASE: std::time::Duration = std::time::Duration::from_secs(10);

/// How long ASIO stays idle (paused or terminally stopped) before the driver is
/// shut down, letting other apps regain it. A short pause/resume within the
/// window keeps the driver (instant resume, no pop); a resume after the release
/// respawns it.
#[cfg(target_os = "windows")]
const ASIO_IDLE_RELEASE: std::time::Duration = std::time::Duration::from_secs(10);

/// The incoming track during a fade. Held in ONE `Option` rather than doubling
/// every per-track field, and with its OWN event channel: the shared
/// `decode_event_rx` carries no stream tag; a second producer on it would make
/// every event ambiguous.
pub(super) struct CrossfadeState {
    cmd_tx: mpsc::Sender<DecodeCommand>,
    /// Kept, not dropped. Without it the promoted decoder can never report
    /// `SeekComplete` (pinning `seeking` forever and leaving cpal muted) nor
    /// `Finished` (leaving the track with no completion path).
    event_rx: mpsc::Receiver<DecodeEvent>,
    handle: Option<std::thread::JoinHandle<()>>,
    reader_cancel: Arc<AtomicBool>,
    decoded: Arc<AtomicU64>,
    /// The incoming track and the load generation it was validated under, as ONE value handed
    /// over already paired by `peek_next_track`, so there is no second read to race. Held as two
    /// fields, the track was validated at the top of `arm_crossfade` and the generation sampled
    /// again at the bottom: a load minting one in between stamped this track with a generation
    /// belonging to a different one, which every replay guard passes. Promotion publishes the
    /// pair untouched, a stale stamp refusing the replay, which is the safe direction.
    next: crate::state::RetainedTrack,
    /// The source publication this fade leaves. A load published since then owns the slot.
    armed_over: crate::state::Publication,
    buffer: RamBuffer,
    /// The disk entry `buffer` was read from, `None` for the preload record's own bytes.
    cached: Option<crate::player::cache::Generation>,
    /// Probed at arm time and carried; promotion rebases the clock and the
    /// format badge without a second probe. Both must keep describing the outgoing
    /// track until the swap is final.
    duration: f64,
    media_format: Option<MediaFormatSnapshot>,
    /// The incoming track reached its end DURING the overlap, i.e. it is shorter
    /// than the fade. Its `Finished` is consumed by the fade's own drain, and
    /// promotion has to replay what that event would have done: complete the track
    /// and store its ciphertext.
    incoming_finished: bool,
    /// Raised by the preload record this fade was bound to when the page retires it.
    name_revoked: Arc<AtomicBool>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum DecodeCommand {
    /// Target seconds plus the identity minted for this dispatch, echoed back untouched.
    Seek(f64, u32),
    Pause,
    Resume,
    Stop,
}

#[derive(Debug, Clone, PartialEq)]
enum DecodeEvent {
    /// Track decoded to completion (EOF).
    Finished,
    /// Decode error (non-fatal, logged).
    Error(String),
    /// Bytes stopped arriving and never came back within `RamBuffer::read`'s own budget (six
    /// cycles of a five second wait). Distinct from `Error`, which drops the cache entry and
    /// moves the queue on, where a dead network is neither the track's fault nor a reason to
    /// skip it. Distinct from `Finished` because announcing it as finished makes TIDAL advance.
    NetworkStalled,
    /// The read ended because someone asked it to (a retired reader, or a cancelled buffer).
    /// Distinct from `Error`, which drops the cache entry and raises a media error: a stop the
    /// control thread asked for has nothing to announce and nothing to destroy, the bytes being
    /// good. Distinct from `Finished` because announcing a stop as finished makes TIDAL advance.
    Stopped,
    /// The answer to one dispatched seek. `position` travels with the event because
    /// reading it back off `decoded_samples` at drain time is racy: ordinary decoding
    /// advances that same counter. By the time the player drains the ack it has moved past
    /// the landing point. `refused` says whether the decoder moved at all.
    SeekComplete {
        gen_id: u32,
        position: f64,
        refused: bool,
    },
}

/// The shared stream with what it plays on, dropped together: the identity cannot outlive it.
struct OpenStream {
    stream: output::OutputStream,
    /// What the session sync binds; `None` when the endpoint could not be read (software gain).
    #[cfg(target_os = "windows")]
    output: Option<crate::platform::volume_sync::OpenOutput>,
}

pub(super) struct PlayerThread<F> {
    cmd_rx: mpsc::Receiver<PlayerCommand>,
    callback: F,
    // Audio output
    cpal_stream: Option<OpenStream>,
    outputs: output::Outputs,
    volume: Arc<AtomicU32>, // f32 bits stored as u32
    // The app's volume (f32 bits), only written by own_level, seeded with a restored level or
    // 1.0. What a switch seeds the exclusive/ASIO digital gain from, never a live
    // GetMasterVolume() query, which can be a fresh 1.0.
    #[cfg(target_os = "windows")]
    last_volume: Arc<AtomicU32>,
    // Digital gain for the exclusive WASAPI render (it bypasses the OS mixer).
    #[cfg(target_os = "windows")]
    exclusive_gain: Arc<AtomicU32>,
    // The app owns a level: restored, set, moved on the mixer, or adopted at cold start. From
    // then on, (re-)inits assert last_volume into the session rather than adopt its level.
    #[cfg(target_os = "windows")]
    volume_baseline_established: bool,
    // Decode thread
    decode_cmd_tx: Option<mpsc::Sender<DecodeCommand>>,
    decode_event_rx: Option<mpsc::Receiver<DecodeEvent>>,
    decode_handle: Option<std::thread::JoinHandle<()>>,
    /// Retires the decode thread's own reader, per-reader: the buffer it was reading
    /// stays usable for the decoder a device switch respawns on it.
    decode_reader_cancel: Option<Arc<AtomicBool>>,
    // Track state
    current_buffer: Option<RamBuffer>,
    current_track_id: Option<String>,
    /// The frontend's id for the committed track, kept beside the canonical one: a
    /// measurement taken here can name the track the frontend will announce it under.
    current_product_id: Option<String>,
    current_format: String,
    /// The generation of the cache entry this track was read from, `None` for a track that was
    /// not a cache hit: the only row a decode failure may retire.
    cached: Option<crate::player::cache::Generation>,
    is_playing: bool,
    has_track: bool,
    /// The bypass backend's last word on the current stream was `active`, said once its device
    /// is open.
    backend_live: bool,
    // The transport state to put back when a seek settles while not playing. `is_playing`
    // covers Active; this REMEMBERS the one the seek interrupted instead of deriving it,
    // because no combination of booleans can tell a fresh load (Ready) from an explicit
    // pause (Paused) from an SDK stop, which is a pause-retain (Stopped).
    idle_state: crate::player::PlaybackState,
    // Whether a same-track re-assert (ReassertResume) should resume: handle_stop
    // sets it to the pre-stop is_playing, a user pause clears it (handle_pause).
    // A user-paused track stays paused on re-assert; a quality-swap's stop->load->play
    // (was playing) still resumes. A re-assert whose load carries the user's
    // play-intent resumes regardless (ReassertResume { want_play }).
    resume_on_reassert: bool,
    // The page that loaded the retained track ended (`PlayerCommand::Orphan`): a play answers no
    // one until a load or a re-assert names a track again. Set by `handle_orphan`, which also
    // withdraws `resume_on_reassert`, cleared by `handle_load` and the re-assert.
    orphaned: bool,
    // Set by `PlayerCommand::Abandon`, cleared by the next load. Read only while the cast owns
    // the track: handed back, the track is this host's to resume.
    abandoned: bool,
    // A play that arrived before the track finished loading, tagged with the load
    // generation it was meant for. Applied once that load reaches the
    // ready state: a play racing ahead of the async load is not dropped, and
    // never applied to a track the user has since skipped past.
    pending_play: Option<u32>,
    // Generation of the in-flight load (set by LoadStarted, cleared by LoadSettled, a stop and
    // a device rebuild). A play with nothing to resume defers to it, not to the retained source.
    loading_gen: Option<u32>,
    // What the latest stop minted, until a load starts: a Play after it re-arms from there.
    stopped_gen: Option<u32>,
    // The stop after which the page was last asked to load its track.
    asked_after: Option<u32>,
    // The load announced and not handled yet, with the latest seek made while it fetches.
    awaited_load: Option<load::AwaitedLoad>,
    current_duration: f64,
    /// Crossfade overlap in seconds, zero when the feature is off. Consulted by
    /// the arming check in `poll_playback` on every tick: a change takes effect
    /// at the next transition; a fade already running keeps the length it armed
    /// with rather than changing mid-ramp.
    crossfade_secs: u8,
    /// The handles shared with the live cpal callback to run a fade. `None` until
    /// a cpal stream is open, and replaced wholesale whenever one is.
    cpal_xfade: Option<CrossfadeLink>,
    /// The cpal stream's seek generation, handed to a fade's incoming decoder. Installed and
    /// replaced with each stream, like `cpal_xfade`.
    cpal_epoch: Option<Arc<seek_epoch::SeekEpoch>>,
    /// Last fade generation this thread has already promoted. The callback bumps
    /// its own counter; a difference is what says "a fade finished".
    xfade_seen_gen: u16,
    /// Url of a staged track a fade already refused. The arming predicate stays
    /// true for the rest of a track once it trips. Without this, a refusal whose
    /// reason cannot change (a differing sample rate, say) is re-evaluated on every
    /// poll tick until the track ends.
    xfade_refused_url: Option<String>,
    /// Url of a staged track a fade is waiting on rather than refusing. Distinct from the field
    /// above, which stops the retry, where this one only stops it from saying so twenty times:
    /// a fade that cannot arm yet must keep trying, and the poll runs four times a second for
    /// the whole tail of a track.
    xfade_waiting_url: Option<String>,
    /// The incoming track while a crossfade runs. `None` at every other moment,
    /// which is what keeps the rest of this struct single-track.
    pending_crossfade: Option<CrossfadeState>,
    // Format of the committed track as last emitted (None for ASIO/exclusive
    // loads, which skip the shared probe); re-sent on ReassertResume.
    last_media_format: Option<MediaFormatSnapshot>,
    // Whether the page was told the committed load's length. A load that fails before it owes the
    // SDK a `Duration(0)` (its `mediaduration` await has no timeout); one that fails after it must
    // not overwrite the length the media controls and the SDK hold.
    duration_announced: bool,
    current_seq: u32,
    // The seq of the latest accepted load. `current_seq` also moves on a stop, which keeps the
    // stream of the load it stops.
    #[cfg(target_os = "windows")]
    load_seq: u32,
    // The generation of the last load handled, which a fade keeps. A released track, or one a stop
    // or a load may have replaced, counts only while that load was the last to publish
    // `CURRENT_TRACK`.
    buffer_load_gen: Option<u32>,
    // Position tracking
    decoded_samples: Arc<AtomicU64>,
    sample_rate: u32,
    channels: u16,
    // Resume
    resume_store: ResumeStore,
    pending_resume_seek: Option<f64>,
    // A user seek that arrived before the exclusive or ASIO stream was ready, tagged
    // with the canonical id of the track it targets. Supersedes pending_resume_seek at
    // stream start (explicit seek wins over auto-resume). Untagged, every load had to
    // drop it: nothing said which track it belonged to.
    #[cfg(target_os = "windows")]
    user_seek_override: Option<(String, f64)>,
    allow_startup_auto_resume: bool,
    // Device
    current_device_id: Option<String>,
    // Concrete name of the open shared output: the shared re-assert guard
    // compares physical identity, not the raw id the load path never stores.
    current_output_name: Option<String>,
    // Is the requested output, found or not, a default selector ("auto"/"default"/none)?
    // On Windows it follows the OS default; a named output is pinned.
    output_is_default: bool,
    // Asks the OS whether a default output exists; a seam for a test to say there is none.
    default_output_present: fn() -> bool,
    // A System Default output was lost with no device left: the next default to appear is
    // reopened, paused, once (`reopen_lost_default_output`), as the official engine re-inits.
    reopen_default_on_arrival: bool,
    // Whose music the events are about, read by the `Player`'s callback as each one is emitted:
    // set by the load that committed it, a stop's owners, a re-assert of the page's track.
    event_owner: Arc<crate::player::OriginCell>,
    // The page's latest device asks, which `GetAudioDevices` and `SetAudioDevice` read.
    device_requests: Arc<crate::player::protocol::DeviceRequests>,
    // WASAPI exclusive
    #[cfg(target_os = "windows")]
    exclusive_handle: Option<ExclusiveHandle>,
    #[cfg(target_os = "windows")]
    is_exclusive_mode: bool,
    #[cfg(target_os = "windows")]
    exclusive_stream_cancel: Option<Arc<AtomicBool>>,
    // Sender to the live exclusive decoder for in-place seeks (no respawn).
    #[cfg(target_os = "windows")]
    exclusive_seek_tx: Option<mpsc::Sender<crate::player::seek_request::SeekRequest>>,
    // Live exclusive stream id: scopes Play/Pause to the adopted stream (mirrors
    // current_asio_stream_id): a premature or stale command cannot act on the
    // old render context.
    #[cfg(target_os = "windows")]
    current_exclusive_stream_id: Option<u32>,
    // Live exclusive position (floor-free, this session): restores the position
    // on an exclusive->shared switch, where resume_store's 1s floor and
    // cross-session persistence would lose it or return a stale offset.
    #[cfg(target_os = "windows")]
    last_exclusive_pos: Option<f64>,
    // Debounced device release: armed by the poll while the device is held with nothing playing
    // and no load under way. Cleared on resume/load/re-engage, and a short pause or a
    // track-change stop->load within the window never releases.
    #[cfg(target_os = "windows")]
    exclusive_release_at: Option<std::time::Instant>,
    // ASIO output (parallel to the exclusive fields; mutually exclusive with it).
    #[cfg(target_os = "windows")]
    asio_handle: Option<AsioHandle>,
    // Debounced driver release: armed by the poll while the driver is held with nothing playing,
    // consumed in poll_asio_events once it elapses with no load/play in between.
    // The next ASIO load respawns the handle (start_asio_playback self-heal).
    #[cfg(target_os = "windows")]
    asio_release_at: Option<std::time::Instant>,
    // Parked ASIO teardown: the control thread drains ASIOStop/Release
    // driver-side; joining froze the command thread. Polled by
    // poll_asio_teardown; gates any ASIO respawn (one driver instance at a time).
    #[cfg(target_os = "windows")]
    asio_teardown: Option<std::thread::JoinHandle<()>>,
    // Device switch parked behind asio_teardown (latest wins), re-dispatched
    // once the teardown drains.
    #[cfg(target_os = "windows")]
    pending_device_switch: Option<(String, super::OutputMode)>,
    #[cfg(target_os = "windows")]
    is_asio_mode: bool,
    #[cfg(target_os = "windows")]
    asio_stream_cancel: Option<Arc<AtomicBool>>,
    // Sender to the live ASIO decoder for in-place seeks (no respawn).
    #[cfg(target_os = "windows")]
    asio_seek_tx: Option<mpsc::Sender<crate::player::seek_request::SeekRequest>>,
    // The live ASIO decoder's stream_id; gates stale Stopped/Completed events (from a
    // superseded stream): they cannot null a newer track's has_track.
    #[cfg(target_os = "windows")]
    current_asio_stream_id: Option<u32>,
    // Live ASIO position (floor-free, this session): restores the position on an
    // asio->shared switch (same rationale as last_exclusive_pos).
    #[cfg(target_os = "windows")]
    last_asio_pos: Option<f64>,
    /// Where the ASIO stream was asked to open, until its decoder lands there: the driver reports
    /// 0:00 meanwhile.
    #[cfg(target_os = "windows")]
    asio_opening_at: Option<f64>,
    // ASIO progress watchdog: anchor reset on Active and on each forward TimeUpdate. If the
    // clock is started+playing but the position never advances within the timeout, a genuine
    // driver failure not recovered by the asio_message reset path -> fall back to shared, and the
    // track still plays (resampled).
    #[cfg(target_os = "windows")]
    asio_watchdog_at: Option<std::time::Instant>,
    #[cfg(target_os = "windows")]
    asio_watchdog_pos: f64,
    // Per-track ASIO skip: the canonical id of a track whose sample rate the device can't clock
    // (RateUnsupported). Its shared re-arm must NOT re-engage ASIO (loop); cleared when a
    // different track loads; other rates keep using ASIO. Does NOT disable ASIO globally.
    #[cfg(target_os = "windows")]
    asio_skip_track: Option<String>,
    // Per-track exclusive skip: same idea for a track whose format the device can't do in
    // exclusive (FormatUnsupported); its re-arm plays shared without re-engaging exclusive,
    // while exclusive stays enabled for other rates. Does NOT disable exclusive globally.
    #[cfg(target_os = "windows")]
    exclusive_skip_track: Option<String>,
    // Volume sync (Windows session volume)
    #[cfg(target_os = "windows")]
    volume_sync: Option<crate::platform::volume_sync::VolumeSync>,
    // After `volume_sync`: fields drop in this order, and COM must outlive the objects it made.
    #[cfg(target_os = "windows")]
    com_guard: Option<crate::platform::volume_sync::ComGuard>,
    #[cfg(target_os = "windows")]
    volume_rx: Option<mpsc::Receiver<crate::platform::volume_sync::SessionState>>,
    #[cfg(target_os = "windows")]
    volume_sync_enabled: bool,
    #[cfg(any(target_os = "windows", test))]
    pending_unmute: bool,
    // Seek state
    seeking: bool,
    seek_target: Option<f64>,
    /// Target of a load's or rebuild's unanswered decoder seek: the position until the answer,
    /// which its Resume waits for.
    reposition: Option<f64>,
    /// Identity of the currently pinned seek, shared by all three backends and echoed back
    /// on settlement. Monotonic, never reset. Distinct from the cpal `SeekEpoch` and
    /// `asio::flush_gen`, which drive ring drains and mean something else entirely.
    seek_ack_gen: u32,
    last_seek_emit: Option<f64>,
    seek_wall_start: Option<std::time::Instant>,
    cpal_muted: Option<Arc<AtomicBool>>,
    cpal_mute_ack: Option<Arc<AtomicBool>>,
    cpal_stream_error: Option<Arc<AtomicU8>>,
    played_samples: Arc<AtomicU64>,
    // Buffering state
    buffer_stalled: bool,
    pending_complete: bool,
    // Shared with `Player` (IPC thread): the committed track, or `None` when nothing is
    // loaded. Set in `handle_load`, cleared on every track-end path. Lets `Player::load` resume
    // a same-track re-assert instead of rebuilding (the reconcile idempotency
    // signal), keyed on the committed track rather than the requested one.
    committed_track: Arc<std::sync::Mutex<Option<CommittedTrack>>>,
    drain_watch: playback::DrainWatch,
    version_emitted: bool,
    // Received commands not yet handled, in arrival order. Only the seek fold pushes during a
    // pass, and only a non-seek: that keeps a pass bounded.
    pending_cmds: VecDeque<PlayerCommand>,
    /// The player's governor. This thread only ever writes its progress.
    governor: crate::audio::bandwidth::GovernorHandle,
    /// The live "Normalize volume" mode, shared with every output path it hands it to.
    normalization: crate::player::normalization::Normalization,
    /// The committed track's loudness factors, which every output stream it opens plays at.
    current_gains: crate::player::normalization::TrackGains,
}

impl<F: Fn(PlayerEvent) + Send + 'static> PlayerThread<F> {
    pub fn new(
        cmd_rx: mpsc::Receiver<PlayerCommand>,
        callback: F,
        #[cfg_attr(not(target_os = "windows"), expect(unused_variables))] volume_sync_enabled: bool,
        restored_level: Option<crate::player::Volume>,
        committed_track: Arc<std::sync::Mutex<Option<CommittedTrack>>>,
        governor: crate::audio::bandwidth::GovernorHandle,
        normalization: crate::player::normalization::Normalization,
    ) -> Self {
        // The level an earlier launch left, full scale on a first launch.
        let gain = restored_level.map_or(1.0, crate::player::Volume::as_gain);
        #[cfg(target_os = "windows")]
        let com_guard = match crate::platform::volume_sync::ComGuard::new() {
            Ok(g) => Some(g),
            Err(e) => {
                crate::vprintln!("[VOLUME] COM init failed: {e}, volume sync disabled");
                None
            }
        };

        // Crossfade off collapses to zero, which every downstream check reads as "no fade".
        // Read through the OnceLock: `boot_settings()` panics when settings were never loaded,
        // as in every unit test.
        let crossfade_secs = crate::state::BOOT_SETTINGS
            .get()
            .filter(|boot| boot.crossfade_enabled)
            .map(|boot| boot.crossfade_secs)
            .unwrap_or(0);
        // The governor sizes what a preload may draw through a shut gate from it: a fade
        // needs its own seconds of the incoming track.
        governor
            .buffer_progress()
            .set_crossfade_secs(crossfade_secs);

        Self {
            cmd_rx,
            callback,
            cpal_stream: None,
            outputs: Default::default(),
            volume: Arc::new(AtomicU32::new(f32::to_bits(gain))),
            #[cfg(target_os = "windows")]
            last_volume: Arc::new(AtomicU32::new(f32::to_bits(gain))),
            #[cfg(target_os = "windows")]
            exclusive_gain: Arc::new(AtomicU32::new(f32::to_bits(gain))),
            // A restored level is newer than the OS session's, which only sees the changes made
            // while shared output synced it: it seeds the session instead of adopting it.
            #[cfg(target_os = "windows")]
            volume_baseline_established: restored_level.is_some(),
            decode_cmd_tx: None,
            decode_event_rx: None,
            decode_handle: None,
            decode_reader_cancel: None,
            current_buffer: None,
            current_track_id: None,
            current_product_id: None,
            current_format: String::new(),
            cached: None,
            is_playing: false,
            idle_state: crate::player::PlaybackState::Ready,
            has_track: false,
            backend_live: false,
            resume_on_reassert: false,
            orphaned: false,
            abandoned: false,
            pending_play: None,
            loading_gen: None,
            stopped_gen: None,
            asked_after: None,
            awaited_load: None,
            current_duration: 0.0,
            crossfade_secs,
            cpal_xfade: None,
            cpal_epoch: None,
            xfade_seen_gen: 0,
            xfade_refused_url: None,
            xfade_waiting_url: None,
            pending_crossfade: None,
            last_media_format: None,
            duration_announced: false,
            current_seq: 0,
            #[cfg(target_os = "windows")]
            load_seq: 0,
            buffer_load_gen: None,
            decoded_samples: Arc::new(AtomicU64::new(0)),
            sample_rate: 44100,
            channels: 2,
            resume_store: ResumeStore::load(),
            pending_resume_seek: None,
            #[cfg(target_os = "windows")]
            user_seek_override: None,
            allow_startup_auto_resume: true,
            current_device_id: None,
            current_output_name: None,
            output_is_default: false,
            default_output_present: output::default_output_exists,
            reopen_default_on_arrival: false,
            event_owner: Arc::new(crate::player::OriginCell::new(
                crate::player::LoadOrigin::Local,
            )),
            device_requests: Arc::default(),
            #[cfg(target_os = "windows")]
            exclusive_handle: None,
            #[cfg(target_os = "windows")]
            is_exclusive_mode: false,
            #[cfg(target_os = "windows")]
            exclusive_stream_cancel: None,
            #[cfg(target_os = "windows")]
            exclusive_seek_tx: None,
            #[cfg(target_os = "windows")]
            current_exclusive_stream_id: None,
            #[cfg(target_os = "windows")]
            last_exclusive_pos: None,
            #[cfg(target_os = "windows")]
            exclusive_release_at: None,
            #[cfg(target_os = "windows")]
            asio_handle: None,
            #[cfg(target_os = "windows")]
            asio_release_at: None,
            #[cfg(target_os = "windows")]
            asio_teardown: None,
            #[cfg(target_os = "windows")]
            pending_device_switch: None,
            #[cfg(target_os = "windows")]
            is_asio_mode: false,
            #[cfg(target_os = "windows")]
            asio_stream_cancel: None,
            #[cfg(target_os = "windows")]
            asio_seek_tx: None,
            #[cfg(target_os = "windows")]
            current_asio_stream_id: None,
            #[cfg(target_os = "windows")]
            last_asio_pos: None,
            #[cfg(target_os = "windows")]
            asio_opening_at: None,
            #[cfg(target_os = "windows")]
            asio_watchdog_at: None,
            #[cfg(target_os = "windows")]
            asio_watchdog_pos: 0.0,
            #[cfg(target_os = "windows")]
            asio_skip_track: None,
            #[cfg(target_os = "windows")]
            exclusive_skip_track: None,
            #[cfg(target_os = "windows")]
            com_guard,
            #[cfg(target_os = "windows")]
            volume_sync: None,
            #[cfg(target_os = "windows")]
            volume_rx: None,
            #[cfg(target_os = "windows")]
            volume_sync_enabled,
            #[cfg(any(target_os = "windows", test))]
            pending_unmute: false,
            seeking: false,
            seek_target: None,
            reposition: None,
            seek_ack_gen: 0,
            last_seek_emit: None,
            seek_wall_start: None,
            cpal_muted: None,
            cpal_mute_ack: None,
            cpal_stream_error: None,
            played_samples: Arc::new(AtomicU64::new(0)),
            buffer_stalled: false,
            pending_complete: false,
            committed_track,
            drain_watch: playback::DrainWatch::default(),
            version_emitted: false,
            pending_cmds: VecDeque::new(),
            governor,
            normalization,
            current_gains: crate::player::normalization::TrackGains::UNITY,
        }
    }

    /// The owner cell the `Player`'s callback reads as each event is emitted.
    pub(super) fn share_event_owner(&mut self, cell: Arc<crate::player::OriginCell>) {
        self.event_owner = cell;
    }

    pub(super) fn share_device_requests(
        &mut self,
        requests: Arc<crate::player::protocol::DeviceRequests>,
    ) {
        self.device_requests = requests;
    }

    /// The music this thread holds now belongs to whoever minted `load_gen`, if it is still the
    /// current generation: a later mint is a load or a stop that sets its own owner.
    fn own_events_of(&self, load_gen: u32) -> bool {
        let (current, origin) = crate::player::current_load();
        let owns = current == load_gen;
        if owns {
            self.event_owner.set(origin);
        }
        owns
    }

    /// Run a stop whose own `stopped` speaks for the music it ends. What follows is its mint's
    /// owner's, unless a newer load was handled first (two requesters can send in the opposite
    /// order to their mints): that load's owner stays.
    fn stop_as(&mut self, owners: crate::player::StopOwners, stop: impl FnOnce(&mut Self)) {
        let before = self.event_owner.get();
        self.event_owner.set(owners.stopped);
        stop(self);
        if !self.own_events_of(owners.minted) {
            self.event_owner.set(before);
        }
    }

    /// A stop bars the load under way: a Play after it waits for no load and re-arms instead.
    /// Skipped once something newer minted, which owns both fields.
    fn retire_load_for_stop(&mut self, minted: u32) {
        if minted == super::current_gen() {
            self.loading_gen = None;
            self.stopped_gen = Some(minted);
        }
    }

    /// Whether a Play resumes the held track. A load stopped or still in flight may have published
    /// over it: the page then names that load's track.
    fn holds_the_source(&self) -> bool {
        let replaced = self.stopped_gen.is_some() || self.loading_gen.is_some();
        self.has_track && (!replaced || self.buffer_load_gen.is_none_or(is_published_by))
    }

    /// What a stream opened for the committed track scales its samples by.
    fn output_gain(&self) -> output::OutputGain {
        output::OutputGain {
            volume: self.volume.clone(),
            normalization: self.normalization.clone(),
            gains: self.current_gains,
        }
    }

    /// Update the committed-track reconcile signal shared with the IPC thread:
    /// `Some` on commit, `None` on every track-end path.
    pub(super) fn set_committed_track(&self, track: Option<CommittedTrack>) {
        *self
            .committed_track
            .lock()
            .unwrap_or_else(|e| e.into_inner()) = track;
    }

    /// Install the buffer of the track becoming current, and retire the two mirrors
    /// that still describe the old one.
    ///
    /// `buffer_stalled` mirrors a flag living on the buffer OBJECT, and `xfade_refused_url`
    /// records a fade refusal decided for the track being replaced. Both are then read as if
    /// they described whatever is current now. `handle_load` retired them by hand and
    /// `promote_crossfade` did not, one checklist in two places that has already cost this
    /// feature three waves of omissions; a single owner for the swap is what stops the fourth.
    ///
    /// Every shared-mode path that makes a DIFFERENT track current comes through here. The
    /// Windows bypass paths install their own buffer without it, and may: `handle_load` has
    /// cleared the stall mirror by then, and `arm_crossfade` refuses to arm there. Nor do the
    /// paths that reinstall a CLONE of the current buffer (a device rebuild, an exclusive or ASIO
    /// respawn): same track, same shared state, both mirrors still correct.
    pub(super) fn set_current_buffer(&mut self, buffer: crate::player::buffer::RamBuffer) {
        // A buffer that stops being current has nobody left to feed, and only the buffer that
        // IS current is ever read for its ciphertext. Both of today's callers already stop it
        // before arriving here, so what this adds is the invariant rather than the stop: the
        // swap has one owner. Guarded on stream identity because the device rebuild and the
        // exclusive and ASIO respawns reinstall a CLONE of the buffer already current, where
        // cancelling would kill the download of the track still playing.
        if let Some(previous) = self.current_buffer.take()
            && !previous.is_same_stream(&buffer)
        {
            previous.cancel_download();
        }
        self.current_buffer = Some(buffer);
        self.buffer_stalled = false;
        self.xfade_refused_url = None;
        self.xfade_waiting_url = None;
    }

    /// Let go of a finished track's bytes, and of a download still parked on a window. An empty
    /// buffer and not `None`, which reads as nothing loaded yet: a change of output mode would
    /// then replay the finished track.
    pub(super) fn release_finished_buffer(&mut self) {
        self.set_current_buffer(crate::player::buffer::RamBuffer::from_complete(Vec::new()));
    }

    pub fn run(&mut self) {
        loop {
            while let Ok(cmd) = self.cmd_rx.try_recv() {
                self.pending_cmds.push_back(cmd);
            }

            // `handle_seek` folds the seeks queued behind its own; the rest of the batch
            // stays in this queue, where the fold can see it.
            while let Some(cmd) = self.pending_cmds.pop_front() {
                self.handle_command(cmd);
            }

            // Poll exclusive WASAPI events
            #[cfg(target_os = "windows")]
            self.poll_exclusive_events();

            // Poll ASIO events
            #[cfg(target_os = "windows")]
            self.poll_asio_events();

            // Reap a drained ASIO teardown and run any parked device switch
            #[cfg(target_os = "windows")]
            self.poll_asio_teardown();

            #[cfg(target_os = "windows")]
            self.drain_session_events();

            // A seek in flight holds the same mute and lifts it with its answer.
            #[cfg(any(target_os = "windows", test))]
            if self.pending_unmute
                && !self.seeking
                && let Some(ref ack) = self.cpal_mute_ack
                && ack.load(Relaxed)
            {
                ack.store(false, Relaxed);
                if let Some(ref muted) = self.cpal_muted {
                    muted.store(false, Relaxed);
                }
                self.pending_unmute = false;
                // The mute held the played count still: the drain check starts over.
                self.drain_watch = Default::default();
            }

            // Poll playback state
            self.poll_playback();

            // Wait for next command. `recv_timeout` only paces this loop while a sender
            // lives: once the last one drops it answers in nanoseconds, so discarding the
            // error turns a 250ms poll into a busy-spin. `Player` holds a sender for its
            // whole life: Disconnected means the player is gone and this thread is done.
            // Same split `ControlCtx::run` already makes on its own `cmd_rx`.
            let timeout = if self.seeking || self.reposition.is_some() {
                Duration::from_millis(1)
            } else if self.pending_complete
                && self.pending_crossfade.is_none()
                && self.is_playing
                && self.cpal_stream.is_some()
            {
                // A late look at the drain lengthens the gap to the next track.
                Duration::from_millis(10)
            } else {
                IDLE_POLL
            };
            match self.cmd_rx.recv_timeout(timeout) {
                Ok(cmd) => {
                    self.pending_cmds.push_back(cmd);
                    while let Ok(cmd) = self.cmd_rx.try_recv() {
                        self.pending_cmds.push_back(cmd);
                    }
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => {
                    // Hand a live driver off unjoined, as the debounced idle release in
                    // `poll_asio_events` does. Letting the field drop instead would call
                    // `AsioHandle::drop`, whose join lasts as long as the driver wants.
                    #[cfg(target_os = "windows")]
                    if let Some(handle) = self.asio_handle.take() {
                        self.asio_teardown = handle.shutdown();
                    }
                    crate::vprintln!("[PLAYER] command channel closed, thread exiting");
                    return;
                }
            }
        }
    }

    fn handle_command(&mut self, cmd: PlayerCommand) {
        match cmd {
            PlayerCommand::Load { request, auto_play } => {
                let auto_play = auto_play && !self.paused_while_fetched(request.load_gen);
                // Auto-play only if the load delivered a live track: a stale load
                // that handle_load rejects must not reach handle_play (it would
                // re-arm and replay after a Stop).
                let loaded = self.handle_load(request, auto_play);
                if auto_play && loaded {
                    crate::vprintln!("[AUTO]   Auto-play after load");
                    self.handle_play();
                }
            }
            PlayerCommand::LoadStarted { generation } => self.handle_load_started(generation),
            PlayerCommand::LoadSettled { generation } => self.handle_load_settled(generation),
            PlayerCommand::Play => self.handle_play(),
            PlayerCommand::ReassertResume {
                want_play,
                product_id,
                track_id,
                read_gen,
            } => self.handle_reassert_resume(want_play, product_id, track_id, read_gen),
            PlayerCommand::Pause => {
                self.handle_pause();
                if let Some(load) = &mut self.awaited_load {
                    load.paused = true;
                }
            }
            PlayerCommand::Stop(event_seq, owners) => {
                self.stop_as(owners, |thread| thread.handle_stop(event_seq));
                self.retire_load_for_stop(owners.minted);
            }
            PlayerCommand::Release(event_seq, owners) => {
                self.stop_as(owners, |thread| thread.handle_release(event_seq));
            }
            PlayerCommand::Orphan => self.handle_orphan(),
            PlayerCommand::Abandon => self.abandoned = true,
            PlayerCommand::Seek(time) => {
                self.handle_seek(time);
                // After the dispatch: a decoder parked for bytes comes back to take it.
                if self.seeking
                    && let Some(ref buf) = self.current_buffer
                {
                    buf.interrupt_for_seek(self.seek_ack_gen);
                }
            }
            PlayerCommand::SetVolume(vol) => self.handle_set_volume(vol),
            PlayerCommand::GetAudioDevices => {
                if self.device_requests.list.take().is_some() {
                    self.handle_get_audio_devices();
                }
            }
            PlayerCommand::DevicesChanged => self.handle_devices_changed(),
            #[cfg(target_os = "windows")]
            PlayerCommand::DefaultOutputChanged => {
                self.reopen_lost_default_output();
                self.rebind_stale_session();
            }
            PlayerCommand::SetAudioDevice => {
                if let Some((id, mode)) = self.device_requests.choice.take() {
                    self.handle_set_audio_device(id, mode);
                }
            }
            PlayerCommand::LoadFailed {
                error,
                code,
                seq,
                load_gen,
                product_id,
            } => self.handle_load_failed(error, code, seq, load_gen, product_id),
            #[cfg(target_os = "windows")]
            PlayerCommand::SetVolumeSync(enabled) => {
                self.handle_set_volume_sync(enabled);
            }
            PlayerCommand::SetCrossfadeSecs(secs) => self.handle_set_crossfade_secs(secs),
        }
    }
}

/// Signals the reader behind `cancel` to stop and wakes it: parked on the buffer, it would
/// see the signal only at its read timeout.
fn retire_reader(cancel: &mut Option<Arc<AtomicBool>>, buffer: Option<&RamBuffer>) {
    if let Some(cancel) = cancel.take() {
        cancel.store(true, std::sync::atomic::Ordering::Relaxed);
        if let Some(buf) = buffer {
            buf.wake_readers();
        }
    }
}

/// Whether the load stamped `load_gen` is the last one that published the listener's source.
fn is_published_by(load_gen: u32) -> bool {
    crate::state::CURRENT_TRACK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .is_published_by(load_gen)
}

/// A copy of the track `CURRENT_TRACK` retains, its lock released on return.
fn retained_track() -> Option<crate::state::RetainedTrack> {
    crate::state::CURRENT_TRACK
        .lock()
        .unwrap_or_else(|e| e.into_inner())
        .retained()
        .cloned()
}

#[cfg(test)]
#[path = "../../../tests/unit/player/thread/wav_fixture.rs"]
pub(super) mod wav_fixture;

#[cfg(test)]
#[path = "../../../tests/unit/player/thread/harness.rs"]
mod harness;
