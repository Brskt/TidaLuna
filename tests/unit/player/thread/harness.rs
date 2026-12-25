//! The player under test shared by the sidecars of `src/player/thread/`, attached once to
//! `thread/mod.rs` by `#[path]`, as `wav_fixture` is.

use crate::player::resume::ResumeStore;
use crate::player::thread::{DecodeCommand, DecodeEvent, PlayerThread};
use crate::player::{LoadRequest, PlaybackState, PlayerCommand, PlayerEvent, ResumePolicy};
use std::sync::mpsc;
use std::sync::{Arc, Mutex};

// The transport methods are plain `&mut self` functions. A test drives them directly:
// no run loop, no audio device, no decode thread. The decode thread's reports arrive on a
// channel the test owns, and the governor is one no other test writes to.

pub(super) type Callback = Box<dyn Fn(PlayerEvent) + Send>;
pub(super) type Spy = Arc<Mutex<Vec<PlayerEvent>>>;

pub(super) struct Harness {
    pub(super) player: PlayerThread<Callback>,
    pub(super) events: Spy,
    /// Stands in for the decode thread's event sender.
    pub(super) decode_events: mpsc::Sender<DecodeEvent>,
    /// Both are held for the test's lifetime, keeping the receivers the player owns from
    /// reporting a hung-up channel.
    _cmd_tx: mpsc::Sender<PlayerCommand>,
    _decode_cmds: mpsc::Receiver<DecodeCommand>,
    /// Holds the resume file; declared last, it outlives the player that writes there.
    _dir: tempfile::TempDir,
}

/// The player `harness()` returns, on a command channel and callback the caller owns: a test of
/// `run()` drops every sender of `cmd_rx`, and `run()` returns on that hang-up.
pub(super) struct Driven {
    pub(super) player: PlayerThread<Callback>,
    /// Stands in for the decode thread's event sender.
    pub(super) decode_events: mpsc::Sender<DecodeEvent>,
    /// What the player sent its decoder, in order.
    pub(super) decode_cmds: mpsc::Receiver<DecodeCommand>,
    /// Holds the resume file; declared last, it outlives the player that writes there.
    _dir: tempfile::TempDir,
}

/// A player holding one loaded, playing shared-path track. Its own directory holds the resume
/// file: no ordering or timing of the calls below can reach the one the running app writes.
pub(super) fn harness() -> Harness {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    let events: Spy = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let Driven {
        player,
        decode_events,
        decode_cmds,
        _dir,
    } = driven(cmd_rx, Box::new(move |ev| sink.lock().unwrap().push(ev)));
    Harness {
        player,
        events,
        decode_events,
        _cmd_tx: cmd_tx,
        _decode_cmds: decode_cmds,
        _dir,
    }
}

pub(super) fn driven(cmd_rx: mpsc::Receiver<PlayerCommand>, callback: Callback) -> Driven {
    let dir = tempfile::tempdir().unwrap();
    let mut player = PlayerThread::new(
        cmd_rx,
        callback,
        false,
        None,
        Arc::new(Mutex::new(None)),
        crate::audio::bandwidth::GovernorHandle::ungoverned(),
        crate::player::normalization::Normalization::default(),
    );

    player.resume_store = ResumeStore::new(dir.path().join("resume_position.json"));

    let (decode_cmd_tx, decode_cmds) = mpsc::channel();
    let (decode_event_tx, decode_event_rx) = mpsc::channel();
    player.decode_cmd_tx = Some(decode_cmd_tx);
    player.decode_event_rx = Some(decode_event_rx);
    player.has_track = true;
    player.is_playing = true;
    player.current_track_id = Some("track-1".to_string());

    Driven {
        player,
        decode_events: decode_event_tx,
        decode_cmds,
        _dir: dir,
    }
}

/// Makes the drain check see `played` as held for longer than an idle poll.
pub(super) fn held_count(player: &mut PlayerThread<Callback>, played: u64) {
    let since = std::time::Instant::now() - std::time::Duration::from_secs(1);
    player.drain_watch = Default::default();
    player
        .drain_watch
        .held(played, since, std::time::Duration::ZERO);
}

/// A stop of this host's own music, in this host's name.
pub(super) fn local_stop() -> crate::player::StopOwners {
    use crate::player::LoadOrigin::Local;
    crate::player::StopOwners::of(Local, Local, crate::player::current_gen())
}

/// The transport state announced last, ignoring position and format events.
pub(super) fn last_state(events: &Spy) -> Option<PlaybackState> {
    events.lock().unwrap().iter().rev().find_map(|ev| match ev {
        PlayerEvent::StateChange(state, _) => Some(*state),
        _ => None,
    })
}

/// The output's error flag as its stream callback leaves it after a fault of `code`.
pub(super) fn fault_flag(code: u8) -> Option<Arc<std::sync::atomic::AtomicU8>> {
    Some(Arc::new(std::sync::atomic::AtomicU8::new(code)))
}

pub(super) fn load_req_of(
    buffer: crate::player::buffer::RamBuffer,
    seq: u32,
    track: &str,
) -> LoadRequest {
    LoadRequest {
        buffer,
        load_gen: crate::player::current_gen(),
        seq,
        track_id: track.to_string(),
        product_id: None,
        resume_policy: ResumePolicy::Restart,
        load_start: std::time::Instant::now(),
        cached: Some(crate::player::cache::Generation::NONE),
        format: "flac".to_string(),
        gains: crate::player::normalization::TrackGains::UNITY,
    }
}

/// Bytes no decoder reads: the stream is opened and named, which is all these cases need.
pub(super) fn load_req(seq: u32, track: &str) -> LoadRequest {
    load_req_of(
        crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
        seq,
        track,
    )
}
