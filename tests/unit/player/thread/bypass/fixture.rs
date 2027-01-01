//! The helpers that the tests of `src/player/thread/bypass/` share, attached once to its `mod.rs`
//! by `#[path]`.

#[cfg(target_os = "windows")]
use crate::player::asio::host::{AsioEvent, AsioHandle};
use crate::player::exclusive::{ExclusiveCommand, ExclusiveEvent, ExclusiveHandle};
#[cfg(target_os = "windows")]
use crate::player::thread::harness::harness;
use crate::player::thread::harness::{Harness, Spy};
use crate::player::{PlaybackState, PlayerEvent};
use crate::state::current_track_fixture::CurrentTrackSlot;
#[cfg(target_os = "windows")]
use std::sync::Arc;
#[cfg(target_os = "windows")]
use std::sync::atomic::AtomicBool;
use std::sync::mpsc;

/// A re-armable track in the process-wide slot. A device switch replays a still-streaming track
/// from it.
///
/// A thin naming of [`CurrentTrackSlot::holding`]: the exclusion and the restore-on-drop come
/// from there, this only says which track a replay-authorising slot holds.
pub(super) struct ReplayableTrack {
    // Named and underscored rather than a tuple field: the slot is held for its Drop, never
    // read, and `dead_code` refuses an unread tuple field.
    _slot: CurrentTrackSlot,
}

impl ReplayableTrack {
    pub(super) fn set(url: &str) -> Self {
        Self {
            _slot: CurrentTrackSlot::holding(crate::state::RetainedTrack {
                track: crate::state::TrackInfo {
                    url: url.to_string(),
                    key: String::new(),
                    format: "flac".to_string(),
                    // Replayability turns on the credential and the format, never the id.
                    product_id: None,
                    gains: crate::player::normalization::TrackGains::UNITY,
                },
                // Stamped as a freshly published source would be: a replay this fixture
                // authorises is one the flush-side guard would also let through.
                load_gen: crate::player::current_gen(),
            }),
        }
    }
}

/// Names no endpoint on any machine: an exclusive render thread fails its device lookup and
/// exits. The ASIO control thread opens a driver only on a stream start, which a three-byte
/// buffer never reaches: nothing in these tests opens real hardware.
pub(super) const NO_SUCH_DEVICE_A: &str = "tidalunar-test: no such device A";
pub(super) const NO_SUCH_DEVICE_B: &str = "tidalunar-test: no such device B";

pub(super) fn replay_requested(events: &Spy) -> bool {
    events
        .lock()
        .unwrap()
        .iter()
        .any(|ev| matches!(ev, PlayerEvent::ReplayRequest { .. }))
}

/// A DASH track as the thread holds it: `load_dash` publishes no retained source, and hands over
/// a buffer that is whole in memory from the start.
pub(super) fn hold_a_dash_track(h: &mut Harness) -> CurrentTrackSlot {
    h.player.current_buffer = Some(crate::player::buffer::RamBuffer::from_complete(vec![
        1, 2, 3,
    ]));
    CurrentTrackSlot::clear()
}

/// `hold_a_dash_track` once its load has landed. `announced`: the page has its length.
pub(super) fn hold_a_landed_track(h: &mut Harness, announced: bool) -> CurrentTrackSlot {
    let slot = hold_a_dash_track(h);
    h.player.buffer_load_gen = Some(0);
    h.player.duration_announced = announced;
    slot
}

/// Exclusive in use with no render thread: the test holds both ends of its channels.
pub(super) fn engage_exclusive(
    h: &mut Harness,
) -> (
    mpsc::Sender<ExclusiveEvent>,
    mpsc::Receiver<ExclusiveCommand>,
) {
    let (handle, events, commands) = ExclusiveHandle::for_test();
    h.player.is_exclusive_mode = true;
    h.player.exclusive_handle = Some(handle);
    (events, commands)
}

/// An ASIO player holding one live stream, with the driver's event channel in the test's hand.
/// The cancel token is the live decoder's: whether a refusal reaches it is the whole question.
#[cfg(target_os = "windows")]
pub(super) fn asio_harness(
    live_stream: u32,
) -> (Harness, mpsc::Sender<AsioEvent>, Arc<AtomicBool>) {
    let mut h = harness();
    // The command receiver is dropped: every send through the handle is already best-effort.
    let (handle, asio_events, _) = AsioHandle::for_test();
    let cancel = Arc::new(AtomicBool::new(false));
    h.player.is_asio_mode = true;
    h.player.asio_handle = Some(handle);
    h.player.asio.stream_id = Some(live_stream);
    h.player.asio.cancel = Some(cancel.clone());
    (h, asio_events, cancel)
}

/// The transport states the player has handed its callback, with the seq each travels under.
pub(super) fn state_stamps(events: &Spy) -> Vec<(PlaybackState, u32)> {
    events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            PlayerEvent::StateChange(state, seq) => Some((*state, *seq)),
            _ => None,
        })
        .collect()
}
