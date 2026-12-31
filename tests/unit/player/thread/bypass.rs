//! Tests for `src/player/thread/bypass/` (the queued seek and the settles in `mod.rs`, the two
//! backends in `exclusive.rs` and `asio.rs`), attached to its `mod.rs` by `#[path]`.

use super::Bypass;
#[cfg(target_os = "windows")]
use super::BypassStart;
use super::queued_seek_survives;
use super::seek_ack_is_current;
use super::verdict_names_current_stream;
#[cfg(target_os = "windows")]
use crate::player::asio::host::{AsioEvent, AsioHandle};
use crate::player::exclusive::{
    EndpointFailure, ExclusiveCommand, ExclusiveEvent, ExclusiveHandle,
};
use crate::player::thread::harness::{Harness, Spy, harness, last_state, load_req, load_req_of};
use crate::player::thread::wav_fixture::wav_s16_mono;
use crate::player::{DeviceErrorKind, PlaybackState, PlayerEvent, ResumePolicy};
use std::sync::atomic::{AtomicBool, Ordering::Relaxed};
use std::sync::{Arc, mpsc};

/// The teardown used to clear the queued seek whatever track was loading next. A restart
/// contracts to position 0 and discards the seek whatever the tag still holds.
#[test]
fn a_queued_seek_survives_only_the_re_arm_of_its_own_track() {
    for (queued_track, track_id, resume_policy, expected) in [
        (
            Some("track-1"),
            "track-1",
            ResumePolicy::Explicit(12.0),
            true,
        ),
        (
            Some("track-1"),
            "track-2",
            ResumePolicy::Explicit(12.0),
            false,
        ),
        (Some("track-1"), "track-1", ResumePolicy::Restart, false),
        (None, "track-1", ResumePolicy::Explicit(12.0), false),
    ] {
        assert_eq!(
            queued_seek_survives(queued_track, track_id, resume_policy),
            expected,
            "queued for {queued_track:?}, loading {track_id:?}, {resume_policy:?}"
        );
    }
}

/// A track change mints a new decoder, and its predecessor's answer must not land on it (stream
/// half). On one live decoder only the generation separates the awaited seek from an earlier
/// one still answering, which would clear the newer seek's pin (generation half).
#[test]
fn only_the_awaited_seeks_own_ack_settles_it() {
    for (current_stream, current_gen, ack_stream, ack_gen, expected) in [
        (Some(8), 3, 7, 3, false),
        (Some(7), 4, 7, 3, false),
        (Some(7), 3, 7, 3, true),
        (None, 3, 7, 3, false),
    ] {
        assert_eq!(
            seek_ack_is_current(current_stream, current_gen, ack_stream, ack_gen),
            expected,
            "current ({current_stream:?}, {current_gen}), ack ({ack_stream}, {ack_gen})"
        );
    }
}

/// A rate-locked device takes seconds to refuse a candidate: a superseded stream's verdict
/// must not mark the track that arrived meanwhile. Two unidentified sides are not the same
/// stream (`None == None` read as a match would mark whatever happened to be playing).
#[test]
fn a_verdict_condemns_a_track_only_when_both_sides_name_the_current_stream() {
    for (current, verdict, expected) in [
        (Some(2), Some(1), false),
        (Some(2), Some(2), true),
        (None, None, false),
        (Some(2), None, false),
        (None, Some(2), false),
    ] {
        assert_eq!(
            verdict_names_current_stream(current, verdict),
            expected,
            "current {current:?}, verdict {verdict:?}"
        );
    }
}

use crate::state::current_track_fixture::CurrentTrackSlot;

/// A re-armable track in the process-wide slot. A device switch replays a still-streaming track
/// from it.
///
/// A thin naming of [`CurrentTrackSlot::holding`]: the exclusion and the restore-on-drop come
/// from there, this only says which track a replay-authorising slot holds.
struct ReplayableTrack {
    // Named and underscored rather than a tuple field: the slot is held for its Drop, never
    // read, and `dead_code` refuses an unread tuple field.
    _slot: CurrentTrackSlot,
}

impl ReplayableTrack {
    fn set(url: &str) -> Self {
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

/// A dead bypass decoder hands the device back, drops the seek sender and keeps the resume point
/// whatever killed it. Only the report differs: an unreadable source is a `MediaError`, a stall
/// is `NetworkLost` and never an error code, which TIDAL would read as an unreadable file.
#[test]
fn a_bypass_decode_failure_frees_the_device_and_keeps_the_resume_point() {
    use crate::player::packet_failure::PacketFailure;
    for (what, cause, error, network_lost) in [
        (
            "an unreadable source",
            PacketFailure::Source,
            "decode packet error: truncated frame",
            false,
        ),
        (
            "a stalled download",
            PacketFailure::Network,
            "decode packet error: no data from the download for 30s",
            true,
        ),
    ] {
        let mut h = harness();
        h.player.is_exclusive_mode = true;
        h.player.exclusive.seek_tx = Some(mpsc::channel().0);
        h.player.seeking = true;
        h.player.resume_store.set("track-1", 42.0);

        h.player
            .settle_bypass_decode_failure(error.to_string(), cause);

        let (media_error, lost) = {
            let events = h.events.lock().unwrap();
            (
                events
                    .iter()
                    .any(|ev| matches!(ev, PlayerEvent::MediaError { .. })),
                events
                    .iter()
                    .any(|ev| matches!(ev, PlayerEvent::NetworkLost { .. })),
            )
        };
        assert_eq!(
            lost, network_lost,
            "{what}: a stall raises the no-connection banner"
        );
        assert_eq!(
            media_error, !network_lost,
            "{what}: an error code reads as an unreadable file, which a stall is not"
        );
        assert!(
            h.player.exclusive.release_at.is_some(),
            "{what}: the device is owed back whatever killed the decoder"
        );
        assert_eq!(
            h.player.resume_store.get("track-1"),
            Some(42.0),
            "{what}: a dead decoder is not a finished track"
        );
        assert!(!h.player.has_track, "{what}");
        assert!(!h.player.is_playing, "{what}");
        assert!(!h.player.seeking, "{what}");
        assert!(
            h.player.exclusive.seek_tx.is_none(),
            "{what}: the sender points at a receiver the dead decoder dropped"
        );
        assert_eq!(h.player.idle_state, PlaybackState::Stopped, "{what}");
        assert_eq!(
            last_state(&h.events),
            Some(PlaybackState::Stopped),
            "{what}"
        );
    }
}

/// The SDK's load() awaits a length with no timeout. A probe that lost the network announced
/// none: left as is, that load stays pending until some later track's length releases it.
#[test]
fn a_bypass_network_loss_before_the_length_settles_the_load() {
    use crate::player::packet_failure::PacketFailure;
    for announced in [false, true] {
        let mut h = harness();
        h.player.is_exclusive_mode = true;
        h.player.duration_announced = announced;
        h.player.current_seq = 4;

        h.player.settle_bypass_decode_failure(
            "probe failed: no data from the download for 30s".to_string(),
            PacketFailure::Network,
        );

        let events = h.events.lock().unwrap();
        let settled = events
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::Duration(d, 4, _) if *d == 0.0));
        assert_eq!(
            settled, !announced,
            "announced {announced}: a length of 0 only for a load still awaiting one: {events:?}"
        );
    }
}

/// `LoadStarted` lands the moment a load begins, its `Load` only once the fetch resolves, and
/// the pause debounce can elapse between the two. Firing there hands back a device the load is
/// about to reopen and vacates the track slot that load is still filling.
#[test]
fn a_release_deadline_waits_for_an_in_flight_load() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.is_playing = false;
    h.player.exclusive.release_at =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));
    h.player.loading_gen = Some(1);

    h.player.poll_exclusive_events();

    assert!(
        h.player.exclusive.release_at.is_some(),
        "an elapsed deadline is the load's to cancel, never this poll's"
    );
    assert!(
        h.player.has_track,
        "a load in flight still owns the track slot it is filling"
    );

    // The other half of the guard: the same elapsed deadline must still fire once no load is
    // pending. Without this the test would pass just as well against a site that never releases.
    h.player.loading_gen = None;
    h.player.poll_exclusive_events();

    assert!(h.player.exclusive.release_at.is_none());
    assert!(!h.player.has_track);
}

/// The release un-adopts the stream, so the decoder's answer to a seek still in flight dies on
/// the stream identity and never lifts the pin. Left standing it outlives the track: the bar
/// stays frozen at the target and resume writes stay suppressed.
#[test]
fn a_release_settles_the_seek_it_strands() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.is_playing = false;
    h.player.idle_state = PlaybackState::Paused;
    h.player.seeking = true;
    h.player.seek_target = Some(150.0);
    h.player.seek_wall_start = Some(std::time::Instant::now());
    h.player.exclusive.release_at =
        Some(std::time::Instant::now() - std::time::Duration::from_millis(1));

    h.player.poll_exclusive_events();

    assert!(
        !h.player.seeking,
        "nothing survives the release to answer that seek"
    );
    assert_eq!(h.player.seek_target, None);
    assert!(h.player.seek_wall_start.is_none());
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Paused),
        "handle_seek announced Seeking and its end is owed, release or not"
    );
    assert!(
        h.events.lock().unwrap().iter().any(|ev| matches!(
            ev,
            PlayerEvent::TimeUpdate(t, _) if (*t - 150.0).abs() < f64::EPSILON
        )),
        "played_position_secs still reads pre-seek, so dropping the target walks the bar back"
    );
}

/// No render thread owns the refused stream: late events must name no one.
#[test]
fn an_exclusive_refusal_drops_the_adoption_it_recovers_from() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;
    h.player.exclusive.stream_id = Some(7);

    h.player
        .rearm_shared(Bypass::Exclusive, DeviceErrorKind::Locked);

    assert!(
        h.player.exclusive.stream_id.is_none(),
        "the refused stream is still the one events are judged against"
    );
}

/// The mirror image, pinned deliberately rather than left to look like an oversight. No ASIO
/// refusal ends the control thread, so a stream adopted after one can be genuinely live; clearing
/// the id here would make its `SeekSettled` fail `seek_ack_is_current` and the seek would never
/// settle for the listener.
#[cfg(target_os = "windows")]
#[test]
fn an_asio_refusal_keeps_an_adoption_that_may_still_be_live() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.asio.stream_id = Some(7);

    h.player
        .rearm_shared(Bypass::Asio, DeviceErrorKind::AsioInitFailed);

    assert_eq!(
        h.player.asio.stream_id,
        Some(7),
        "the ASIO control thread survives its refusals; a newer stream may already be adopted"
    );
}

/// A backend falling back to shared with neither held bytes nor a source to load must end it, or
/// the page, the OS controls and a phone stay on "playing". The end names the product and the
/// device failure, and settles the SDK's load only when its length was never announced (a 0
/// mid-play overwrites the length the OS controls show). A backend that held no track says nothing.
#[test]
fn a_fallback_with_nothing_to_re_arm_ends_the_track_it_held() {
    let kind = DeviceErrorKind::Locked;
    for (had_track, announced) in [(true, true), (true, false), (false, false)] {
        let mut h = harness();
        let _slot = CurrentTrackSlot::clear();
        h.player.has_track = had_track;
        h.player.duration_announced = announced;
        h.player.current_product_id = Some("42".to_string());
        h.player.current_seq = 9;

        h.player.rearm_shared(Bypass::Exclusive, kind);

        let events = h.events.lock().unwrap();
        if !had_track {
            assert!(events.is_empty(), "no track, nothing to end");
            continue;
        }
        let named = |ev: &PlayerEvent| {
            matches!(ev, PlayerEvent::MediaError { seq: 9, product_id: Some(p), cause: Some(c), .. }
                if p == "42" && *c == kind)
        };
        let ended =
            |ev: &PlayerEvent| matches!(ev, PlayerEvent::StateChange(PlaybackState::Stopped, 9));
        let settled = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(d, 9, Some(p)) if *d == 0.0 && p == "42");
        let in_order = match events.as_slice() {
            [error, state] if announced => named(error) && ended(state),
            [error, length, state] if !announced => named(error) && settled(length) && ended(state),
            _ => false,
        };
        assert!(
            in_order,
            "announced {announced}: wanted the error, the length owed, then the end; got {events:?}"
        );
        assert_eq!(h.player.idle_state, PlaybackState::Stopped);
        assert!(h.player.current_track_id.is_none());
    }
}

#[test]
fn a_seek_with_no_live_asio_decoder_is_queued_against_the_current_track() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.has_track = false;

    h.player.handle_seek(30.0);

    assert_eq!(
        h.player.user_seek_override,
        Some(("track-1".to_string(), 30.0))
    );
    assert_eq!(
        h.player.take_user_seek_override(),
        Some(30.0),
        "the stream start reads the position back out from under the tag"
    );
}

/// A decode failure drops the track identity before the SDK's recovery reload: an untagged seek
/// queued there would reach whichever track loads next. Dropping it is the deliberate half; the
/// silence was not, and nothing will ever make the target the transport already took come true.
#[test]
fn a_dropped_queued_seek_still_answers_with_the_backend_position() {
    let mut h = harness();
    h.player.is_asio_mode = true;
    h.player.has_track = false;
    h.player.current_track_id = None;
    h.player.asio.last_pos = Some(12.5);

    h.player.handle_seek(30.0);

    assert!(
        h.player.user_seek_override.is_none(),
        "the answer replaces the silence, not the drop: an untagged seek is still discarded"
    );
    let positions: Vec<f64> = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            PlayerEvent::TimeUpdate(t, _) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        vec![12.5],
        "the transport hears where the backend stands, not a target it will never reach"
    );
}

/// The whole chain a queued seek has to survive, which nothing exercised in one piece: a
/// parked switch, the shared fallback, the reap, and the backend that spends it.
#[cfg(target_os = "windows")]
#[test]
fn a_queued_seek_survives_a_parked_switch_through_the_reap() {
    let mut h = harness();
    h.player.is_playing = false;
    // No buffer to reuse: the switch takes its still-streaming arm and spawns no decoder.
    h.player.current_buffer = None;
    h.player.is_asio_mode = true;
    h.player.asio_handle = None;
    h.player.pending_device_switch = Some(("dev-1".to_string(), crate::player::OutputMode::Asio));
    h.player.user_seek_override = Some(("track-1".to_string(), 45.0));
    // A live track the switch can re-arm: with no buffer to reuse, it replays this one.
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");

    let started = h.player.start_bypass(
        crate::player::buffer::RamBuffer::from_complete(vec![1, 2, 3]),
        true,
    );
    assert_eq!(
        started,
        BypassStart::NotEngaged,
        "a parked switch owns the next handle"
    );
    assert!(!h.player.is_asio_mode, "so this load plays shared");

    // Standing in for the shared fallback, which needs a real device to reach.
    if let Some(queued) = h.player.take_user_seek_override() {
        h.player.pending_resume_seek = Some(queued);
    }

    h.player.asio_teardown = Some(std::thread::spawn(|| {}));
    while !h.player.asio_teardown.as_ref().unwrap().is_finished() {
        std::thread::yield_now();
    }
    h.player.poll_asio_teardown();
    assert!(
        h.player.pending_device_switch.is_none(),
        "switch dispatched"
    );
    assert!(h.player.is_asio_mode, "ASIO owns the session again");

    assert_eq!(
        h.player.take_start_position(),
        Some(45.0),
        "the seek the listener asked for outlived the fallback and the reap"
    );
}

/// A mode picked while the driver drains is judged against the track playing at the reap. One it
/// cannot play goes to shared: keeping the current output would keep none.
#[cfg(target_os = "windows")]
#[test]
fn a_mode_the_track_cannot_play_parked_behind_the_drain_ends_in_shared() {
    let mut h = harness();
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");
    h.player.current_buffer = None;
    h.player.is_asio_mode = true;
    h.player.asio.skip_track = Some("track-1".to_string());
    h.player.pending_device_switch = Some(("dev-1".to_string(), crate::player::OutputMode::Asio));

    h.player.poll_asio_teardown();

    assert!(!h.player.is_asio_mode);
    assert!(replay_requested(&h.events), "nothing plays the track");
}

/// Names no endpoint on any machine: an exclusive render thread fails its device lookup and
/// exits. The ASIO control thread opens a driver only on a stream start, which a three-byte
/// buffer never reaches: nothing in these tests opens real hardware.
const NO_SUCH_DEVICE_A: &str = "tidalunar-test: no such device A";
const NO_SUCH_DEVICE_B: &str = "tidalunar-test: no such device B";

fn replay_requested(events: &Spy) -> bool {
    events
        .lock()
        .unwrap()
        .iter()
        .any(|ev| matches!(ev, PlayerEvent::ReplayRequest { .. }))
}

/// A DASH track as the thread holds it: `load_dash` publishes no retained source, and hands over
/// a buffer that is whole in memory from the start.
fn hold_a_dash_track(h: &mut Harness) -> CurrentTrackSlot {
    h.player.current_buffer = Some(crate::player::buffer::RamBuffer::from_complete(vec![
        1, 2, 3,
    ]));
    CurrentTrackSlot::clear()
}

/// `hold_a_dash_track` once its load has landed. `announced`: the page has its length.
fn hold_a_landed_track(h: &mut Harness, announced: bool) -> CurrentTrackSlot {
    let slot = hold_a_dash_track(h);
    h.player.buffer_load_gen = Some(0);
    h.player.duration_announced = announced;
    slot
}

/// Exclusive in use with no render thread: the test holds both ends of its channels.
fn engage_exclusive(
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

/// A device pick while a DASH track plays exclusive. TIDAL commits the pick whatever Rust does;
/// a refusal here leaves the UI on a device the audio never moved to.
#[test]
fn a_dash_track_in_exclusive_moves_to_the_device_picked() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);
    h.player.is_exclusive_mode = true;
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    let decoder_on_a = Arc::new(AtomicBool::new(false));
    h.player.exclusive.cancel = Some(decoder_on_a.clone());

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_B.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(
        decoder_on_a.load(Relaxed),
        "the decoder on device A was never retired"
    );
    assert_eq!(
        h.player.current_device_id.as_deref(),
        Some(NO_SUCH_DEVICE_B)
    );
    assert!(h.player.is_exclusive_mode);
    assert!(
        h.player.exclusive_handle.is_some(),
        "no render thread for device B"
    );
    assert!(
        h.player.has_track && h.player.exclusive.stream_id.is_some(),
        "the bytes in memory are the whole track: it restarts on them"
    );
    assert!(!replay_requested(&h.events));
}

/// A device pick after the track ended. Its bytes are still in memory, and restarting on them
/// played, paused, a track the listener had finished, under a product the page had refused.
#[test]
fn a_device_pick_after_the_track_ended_brings_nothing_back() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);
    h.player.is_exclusive_mode = true;
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    // What every way a track ends leaves: no backend, no identity. Its load is still the last one
    // published (the empty slot's generation): only the lost identity tells it from a release.
    h.player.has_track = false;
    h.player.current_track_id = None;
    h.player.buffer_load_gen = Some(0);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_B.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(!h.player.has_track);
    assert!(
        h.player.exclusive.stream_id.is_none(),
        "a decoder was spawned for a track that had ended"
    );
    assert!(!replay_requested(&h.events));
}

/// The exclusive toggle while a DASH track plays shared. TIDAL shows exclusive from the moment it
/// sends this. The audio has to follow.
#[test]
fn a_shared_dash_track_follows_the_exclusive_toggle() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(h.player.is_exclusive_mode, "the toggle was refused");
    assert_eq!(
        h.player.current_device_id.as_deref(),
        Some(NO_SUCH_DEVICE_A)
    );
    assert!(h.player.exclusive_handle.is_some());
    assert!(h.player.has_track && h.player.exclusive.stream_id.is_some());
    assert!(!replay_requested(&h.events));
}

#[cfg(target_os = "windows")]
#[test]
fn a_shared_dash_track_follows_the_asio_toggle() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Asio,
    );

    assert!(h.player.is_asio_mode, "the toggle was refused");
    assert_eq!(
        h.player.current_device_id.as_deref(),
        Some(NO_SUCH_DEVICE_A)
    );
    assert!(h.player.asio_handle.is_some());
    assert!(h.player.has_track && h.player.asio.stream_id.is_some());
    assert!(!replay_requested(&h.events));
}

/// Leaving ASIO drains the driver first, parking the switch for the teardown poll to replay. A
/// DASH track used to be refused before it ever got parked.
#[cfg(target_os = "windows")]
#[test]
fn a_dash_track_in_asio_parks_its_way_back_to_shared() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);
    let (handle, _driver_events, _driver_cmds) = AsioHandle::for_test();
    h.player.is_asio_mode = true;
    h.player.asio_handle = Some(handle);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_B.to_string(),
        crate::player::OutputMode::Shared,
    );

    assert!(
        h.player.asio_handle.is_none(),
        "the ASIO handle was never torn down"
    );
    assert_eq!(
        h.player.pending_device_switch,
        Some((
            NO_SUCH_DEVICE_B.to_string(),
            crate::player::OutputMode::Shared
        ))
    );
}

#[test]
fn a_switch_under_an_unlanded_dash_load_leaves_that_load_in_flight() {
    let mut h = harness();
    let _slot = CurrentTrackSlot::clear();
    let (streaming, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
    h.player.current_buffer = Some(streaming);
    h.player.loading_gen = Some(41);
    h.player.pending_play = Some(41);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(h.player.is_exclusive_mode, "the toggle was refused");
    assert!(h.player.exclusive_handle.is_some());
    assert!(
        !h.player.has_track,
        "the torn-down track has no backend left"
    );
    assert!(!h.player.is_playing);
    assert_eq!(
        (h.player.loading_gen, h.player.pending_play),
        (Some(41), Some(41)),
        "nothing superseded that load: a play arriving before it lands still waits for it"
    );
    assert!(!replay_requested(&h.events));
}

/// The sibling the case above must not turn into: a still-streaming track with a retained
/// source comes back through a fresh load of it, which owns the load bookkeeping from here.
#[test]
fn a_switch_on_a_streaming_track_replays_its_retained_source() {
    let mut h = harness();
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");
    let (streaming, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
    h.player.current_buffer = Some(streaming);
    h.player.buffer_load_gen = Some(crate::player::current_gen());
    h.player.loading_gen = h.player.buffer_load_gen;

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(h.player.is_exclusive_mode);
    assert!(!h.player.has_track);
    assert_eq!(
        h.player.loading_gen, None,
        "the replay's own load replaces it"
    );
    assert!(h.events.lock().unwrap().iter().any(|ev| matches!(
        ev,
        PlayerEvent::ReplayRequest { track, play: true, .. }
            if track.url == "https://example.invalid/track-1.flac"
    )));
}

/// A bypass seek outside the seek protocol gets no pin and no announcement: the render's
/// pre-seek position walks the bar back, and the frontend has to guess.
#[test]
fn a_bypass_seek_pins_and_announces_only_once_dispatched() {
    let mut h = harness();
    h.player.is_exclusive_mode = true;

    // No decoder to receive it: announcing would pin a target that can never converge.
    h.player.handle_seek(30.0);
    assert!(
        !h.player.seeking,
        "a seek nobody received must not pin the UI"
    );
    assert_eq!(h.player.seek_target, None);
    assert_eq!(
        last_state(&h.events),
        None,
        "nothing dispatched means no settle is owed"
    );

    let (tx, rx) = mpsc::channel();
    h.player.exclusive.seek_tx = Some(tx);
    h.player.handle_seek(45.0);

    assert_eq!(rx.try_recv().ok().map(|r| r.secs), Some(45.0));
    assert!(h.player.seeking);
    assert_eq!(h.player.seek_target, Some(45.0));
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Seeking),
        "a dispatched seek is announced; its settle then has something to close"
    );
}

/// The bypass paths returned from `handle_load` without announcing anything, where the shared
/// path announces `Ready`. The frontend kept its last `active` and ran its own clock through a
/// device open that costs seconds on a rate-locked interface, then the bar snapped back.
#[tokio::test]
async fn a_bypass_load_announces_that_nothing_plays_yet() {
    // Same reason as its siblings: the generation sampled below has to still be current when
    // `handle_load` re-reads it, or the branch under test is never reached at all.
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    // A handle with no render thread behind it: nothing answers for the device. That is the
    // window under test: the device is not open, and nothing downstream can speak for it.
    let _ends = engage_exclusive(&mut h);

    let delivered = h.player.handle_load(load_req(1, "track-1"), false);

    assert!(delivered, "the exclusive branch owns this load");
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Ready),
        "a track whose device has not opened yet must not read as playing"
    );
}

/// A park takes the handle, and the switch behind it starts the track at the queued position. A
/// Play landing in that window must not tell the page that position: no decoder has taken it.
#[test]
fn a_play_during_an_asio_park_leaves_the_position_to_the_switch() {
    let mut h = harness();
    h.player.is_asio_mode = true;

    h.player.pending_device_switch = Some(("default".into(), crate::player::OutputMode::Shared));
    h.player.asio.last_pos = Some(37.5);
    h.player.pending_resume_seek = Some(120.0);
    h.player.is_playing = false;

    h.player.handle_play();

    let positions: Vec<f64> = h
        .events
        .lock()
        .unwrap()
        .iter()
        .filter_map(|ev| match ev {
            PlayerEvent::TimeUpdate(t, _) => Some(*t),
            _ => None,
        })
        .collect();
    assert_eq!(
        positions,
        Vec::<f64>::new(),
        "announcing 120.0 would report a position no decoder holds yet"
    );
    assert_eq!(h.player.asio.last_pos, Some(37.5));
    assert_eq!(
        h.player.take_start_position(),
        Some(120.0),
        "the switch starts the track there"
    );
    assert!(h.player.is_playing);
}

/// An ASIO player holding one live stream, with the driver's event channel in the test's hand.
/// The cancel token is the live decoder's: whether a refusal reaches it is the whole question.
#[cfg(target_os = "windows")]
fn asio_harness(live_stream: u32) -> (Harness, mpsc::Sender<AsioEvent>, Arc<AtomicBool>) {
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

/// A refusal from a stream already superseded must not reach the track that replaced it (the
/// format half reads the TRACK's channel count); named for the stream still live it keeps every
/// effect, a rate refusal also barring the track from re-engaging ASIO. The exclusive twin
/// re-arms shared on any refusal, and may: no ASIO refusal takes the control thread down.
#[cfg(target_os = "windows")]
#[test]
fn an_asio_refusal_acts_only_for_the_stream_still_live() {
    for (rate, refused_stream, acts, skipped) in [
        (true, 1, false, None),
        (false, 1, false, None),
        (false, 2, true, None),
        (true, 2, true, Some("track-1")),
    ] {
        let (mut h, asio_events, cancel) = asio_harness(2);
        let stream_id = Some(refused_stream);
        let refusal = if rate {
            AsioEvent::RateUnsupported { stream_id }
        } else {
            AsioEvent::FormatUnsupported { stream_id }
        };

        asio_events.send(refusal).unwrap();
        h.player.poll_asio_events();

        let row = format!("rate: {rate}, refused stream {refused_stream} of live 2");
        assert_eq!(!h.player.is_asio_mode, acts, "ASIO state after {row}");
        assert_eq!(cancel.load(Relaxed), acts, "decoder cancel after {row}");
        if rate {
            assert_eq!(
                h.player.asio.skip_track.as_deref(),
                skipped,
                "skip after {row}"
            );
        }
    }
}

/// The transport states the player has handed its callback, with the seq each travels under.
fn state_stamps(events: &Spy) -> Vec<(PlaybackState, u32)> {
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

/// Track A's stream is paused by the skip that loads B, and the backend reports it only once
/// the stop and reset of a dirty endpoint are done, after B has loaded and moved the seq. Under
/// B's seq the Connect receiver hears it as B's own.
#[tokio::test]
async fn a_retired_bypass_streams_pause_keeps_the_seq_of_its_load() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    let _ = h.player.handle_load(load_req(2, "track-2"), false);
    h.events.lock().unwrap().clear();

    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Paused,
        })
        .unwrap();
    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 2,
            state: PlaybackState::Active,
        })
        .unwrap();
    h.player.poll_exclusive_events();

    assert_eq!(
        state_stamps(&h.events),
        vec![(PlaybackState::Paused, 1), (PlaybackState::Active, 2)],
        "A's pause is B's, or B's own state lost its seq"
    );
}

/// A stop says `stopped` alone. The backend's ack of the pause the stop sends it lands after that,
/// and would leave the page and the SDK on `paused` for a track just reset.
#[tokio::test]
async fn a_stopped_bypass_streams_pause_ack_stays_off_the_page() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    h.player.handle_stop(3);
    h.events.lock().unwrap().clear();

    exclusive_events
        .send(ExclusiveEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Paused,
        })
        .unwrap();
    h.player.poll_exclusive_events();

    assert!(
        state_stamps(&h.events).is_empty(),
        "the stop's own pause ack reached the page after its `stopped`"
    );
}

/// A stop keeps the pipeline for a same-track re-assert; the resume that follows it is
/// answered by the very stream the stop left in place. The SDK drops anything below the newest
/// seq it has heard, the stop's included: stamped with the load's, that `active` would never
/// reach it.
#[cfg(target_os = "windows")]
#[tokio::test]
async fn a_stop_leaves_the_stream_it_keeps_answering_under_the_newest_seq() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let (mut h, asio_events, _cancel) = asio_harness(0);
    let _ = h.player.handle_load(load_req(1, "track-1"), false);
    h.player.handle_stop(3);
    // The resume the backend's `active` answers.
    h.player.handle_play();
    h.events.lock().unwrap().clear();

    asio_events
        .send(AsioEvent::StateChange {
            opened_under: 1,
            state: PlaybackState::Active,
        })
        .unwrap();
    h.player.poll_asio_events();

    assert_eq!(
        state_stamps(&h.events),
        vec![(PlaybackState::Active, 3)],
        "a resume after a stop travelled under the seq the SDK already moved past"
    );
}

/// The player names the load on the stream's own `StartStream`, which is where every state the
/// backend reports for it takes its seq from.
#[cfg(target_os = "windows")]
#[tokio::test]
async fn an_asio_stream_is_opened_under_the_seq_of_the_load_that_spawned_it() {
    use crate::player::asio::host::AsioCommand;
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (handle, _events, commands) = AsioHandle::for_test();
    h.player.is_asio_mode = true;
    h.player.asio_handle = Some(handle);
    let wav = wav_s16_mono(44_100, &[1, 2, 3, 4]);
    let _ = h.player.handle_load(
        load_req_of(
            crate::player::buffer::RamBuffer::from_complete(wav),
            7,
            "track-7",
        ),
        false,
    );

    match commands.recv() {
        Ok(AsioCommand::StartStream { opened_under, .. }) => assert_eq!(opened_under, 7),
        _ => panic!("the decoder's first word was not the StartStream of the load"),
    }
}

/// The exclusive render survives a release, and a stream it was still opening can report after
/// it: a startup failure skips the track, a completion lands after the Stopped. After a release
/// neither may be heard, and the decoder must be stopped.
#[test]
fn a_released_exclusive_stream_says_nothing_after_the_release() {
    use crate::player::packet_failure::PacketFailure;
    let mut h = harness();
    // Held open: the release still sends the render its ReleaseDevice.
    let (exclusive_events, _commands) = engage_exclusive(&mut h);
    let decoder = Arc::new(AtomicBool::new(false));
    h.player.exclusive.cancel = Some(decoder.clone());
    h.player.exclusive.stream_id = Some(7);

    h.player.handle_release(5);

    assert!(
        decoder.load(Relaxed),
        "the released stream's decoder runs on"
    );

    exclusive_events
        .send(ExclusiveEvent::StartupFailed {
            stream_id: 7,
            error: "probe failed".to_string(),
            cause: PacketFailure::Source,
        })
        .unwrap();
    exclusive_events.send(ExclusiveEvent::Completed(7)).unwrap();
    h.player.poll_exclusive_events();

    let events = h.events.lock().unwrap();
    assert!(
        !events.iter().any(|ev| matches!(
            ev,
            PlayerEvent::MediaError { .. }
                | PlayerEvent::NetworkLost { .. }
                | PlayerEvent::StateChange(PlaybackState::Completed, _)
        )),
        "the released stream spoke after the release: {events:?}"
    );
}

#[tokio::test]
async fn an_exclusive_stream_is_opened_under_the_seq_of_the_load_that_spawned_it() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let (_events, commands) = engage_exclusive(&mut h);
    let wav = wav_s16_mono(44_100, &[1, 2, 3, 4]);
    let _ = h.player.handle_load(
        load_req_of(
            crate::player::buffer::RamBuffer::from_complete(wav),
            7,
            "track-7",
        ),
        false,
    );

    match commands.recv() {
        Ok(ExclusiveCommand::StartStream(start)) => assert_eq!(start.opened_under, 7),
        _ => panic!("the decoder's first word was not the StartStream of the load"),
    }
}

/// The watchdog reads a frozen position as a dead clock. Under a network wait it is the ring that
/// starved, and ASIO was lost for the track with nothing said.
#[cfg(target_os = "windows")]
#[test]
fn a_reader_waiting_on_the_network_holds_the_asio_watchdog() {
    let _slot = CurrentTrackSlot::clear();
    let (mut h, _driver_events, _cancel) = asio_harness(1);
    let (streaming, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
    let mut reader = streaming.clone();
    let read = std::thread::spawn(move || std::io::Read::read(&mut reader, &mut [0u8; 8]));
    while !streaming.is_stalled() {
        std::thread::yield_now();
    }
    h.player.current_buffer = Some(streaming.clone());
    h.player.asio_watchdog_at =
        std::time::Instant::now().checked_sub(std::time::Duration::from_secs(3));

    h.player.poll_asio_events();

    streaming.cancel();
    let _ = read.join();
    assert!(
        h.player.is_asio_mode,
        "a network wait was judged a clock the driver cannot run"
    );
}

/// A device held with nothing playing silences every other application. It stays with a load in
/// flight, and with a stream still opening, which owes the page the length `load()` awaits.
#[cfg(target_os = "windows")]
#[test]
fn a_device_held_with_nothing_playing_arms_its_release() {
    for asio in [false, true] {
        for (loading, has_track, announced, armed) in [
            (None, true, true, true),
            (Some(1), true, true, false),
            (None, true, false, false),
            // It failed before its length: nothing is owed, and the device comes back.
            (None, false, false, true),
        ] {
            let mut h = harness();
            h.player.is_playing = false;
            h.player.loading_gen = loading;
            h.player.has_track = has_track;
            h.player.duration_announced = announced;
            let (asio_handle, _driver_events, _driver_cmds) = AsioHandle::for_test();
            let (exclusive_handle, _events, _commands) = ExclusiveHandle::for_test();
            let got = if asio {
                h.player.is_asio_mode = true;
                h.player.asio_handle = Some(asio_handle);
                h.player.poll_asio_events();
                h.player.asio.release_at.is_some()
            } else {
                h.player.is_exclusive_mode = true;
                h.player.exclusive_handle = Some(exclusive_handle);
                h.player.exclusive.stream_id = Some(7);
                h.player.poll_exclusive_events();
                h.player.exclusive.release_at.is_some()
            };
            assert_eq!(
                got, armed,
                "asio {asio}, loading {loading:?}, held {has_track}, announced {announced}"
            );
        }
    }
}

/// A Play after a stop cut another track's load opened that track where the held one stood.
#[test]
fn a_replay_takes_the_held_position_only_for_the_source_it_measured() {
    let _track = ReplayableTrack::set("https://example.invalid/track-2.flac");
    let published = crate::player::thread::retained_track().unwrap().load_gen;
    for (buffer_gen, expected) in [(published, Some(120.0)), (published.wrapping_sub(1), None)] {
        let mut h = harness();
        h.player.is_exclusive_mode = true;
        h.player.has_track = false;
        h.player.exclusive.last_pos = Some(120.0);
        h.player.buffer_load_gen = Some(buffer_gen);

        h.player.handle_play();

        assert!(h.events.lock().unwrap().iter().any(
            |ev| matches!(ev, PlayerEvent::ReplayRequest { position, .. } if *position == expected)
        ));
    }
}

/// After an idle release or a lost backend, the track comes back on its head in memory: a new load
/// fails offline or with no device. A newer source, or a partial head with its length awaited,
/// takes a load. A stop alone does not: TIDAL stops a track and loads the same one to play it.
#[test]
fn a_held_head_comes_back_without_a_new_load() {
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");
    let published = crate::player::thread::retained_track().unwrap().load_gen;
    let (stop, replaced) = (Some(published), published + 1);
    for (released, exclusive, announced, stopped, held_gen, replayed) in [
        (true, true, true, None, published, false),
        (true, false, true, None, published, false),
        (false, false, true, None, published, false),
        (true, true, false, None, published, true),
        (true, false, true, stop, published, false),
        (true, false, true, stop, replaced, true),
    ] {
        let mut h = harness();
        let (buffer, writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
        let _ = writer.write_counted(b"fLaC");
        let (handle, _events, _commands) = ExclusiveHandle::for_test();
        h.player.is_exclusive_mode = exclusive;
        h.player.exclusive_handle = Some(handle);
        h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
        h.player.current_buffer = Some(buffer);
        h.player.buffer_load_gen = Some(held_gen);
        h.player.duration_announced = announced;
        h.player.stopped_gen = stopped;
        h.player.has_track = !released;

        if released {
            h.player.handle_play();
        } else {
            h.player
                .rearm_shared(Bypass::Exclusive, DeviceErrorKind::Locked);
        }

        assert_eq!(
            replay_requested(&h.events),
            replayed,
            "released {released}, exclusive {exclusive}, announced {announced}, stopped {stopped:?}, held {held_gen}"
        );
        h.player.stop_decode();
    }
}

/// By itself, TIDAL picks a device that comes back, a moment before that device can open: only a
/// Play may open it, or speak of it. The track then starts where the loss or a later seek left it,
/// and a seek that no decoder would take moves nothing.
#[test]
fn a_device_picked_again_after_its_loss_opens_at_the_next_play() {
    use crate::player::OutputMode::{Exclusive, Shared};
    // (seeks, made before the pick, then a Play that finds no output) -> where the track starts
    let cases: [(&[f64], bool, bool, f64); 4] = [
        (&[], false, false, 26.0),
        (&[120.0, 201.0], false, false, 120.0),
        (&[200.0], true, false, 26.0),
        (&[120.0], true, true, 120.0),
    ];
    for (seeks, sought_first, played_away, expected) in cases {
        let case = format!("seeks {seeks:?}, first {sought_first}, played away {played_away}");
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        h.player.current_duration = 200.0;
        let (events, _commands) = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.exclusive.last_pos = Some(26.0);
        let lost = EndpointFailure::Lost("unplugged".into());
        events.send(ExclusiveEvent::EndpointFailed(lost)).unwrap();
        h.player.poll_exclusive_events();
        assert!(!h.player.is_exclusive_mode, "{case}: on after the loss");
        h.player
            .handle_set_audio_device(NO_SUCH_DEVICE_A.to_string(), Shared);
        let seek = |h: &mut Harness| seeks.iter().for_each(|secs| h.player.handle_seek(*secs));
        if sought_first {
            seek(&mut h);
            h.player.handle_pause();
            let events = h.events.lock().unwrap();
            let shown = events.iter().rev().find_map(|ev| match ev {
                PlayerEvent::TimeUpdate(at, _) => Some(*at),
                _ => None,
            });
            assert_eq!(shown, Some(expected), "{case}");
        }
        if played_away {
            h.player.handle_play();
        }

        h.player
            .handle_set_audio_device(NO_SUCH_DEVICE_A.to_string(), Exclusive);
        assert_eq!(h.player.exclusive.stream_id, None, "{case}");
        // The device is still missing when the render looks it up.
        let (handle, events, _commands) = ExclusiveHandle::for_test();
        h.player.exclusive_handle = Some(handle);
        events
            .send(ExclusiveEvent::DeviceNotFound("gone".into()))
            .unwrap();
        drop(events);
        h.events.lock().unwrap().clear();
        h.player.poll_exclusive_events();
        assert!(
            h.events.lock().unwrap().is_empty(),
            "{case}: {:?}",
            h.events
        );

        if !sought_first {
            seek(&mut h);
        }
        h.player.handle_play();

        assert!(h.player.exclusive.stream_id.is_some(), "{case}");
        assert!(h.player.is_playing, "{case}");
        assert_eq!(h.player.exclusive.last_pos, Some(expected), "{case}");
    }
}

/// The refusals that wait for the next Play when nothing plays.
const REFUSALS: [&str; 4] = ["lookup", "open", "busy", "format"];

/// Picks exclusive with nothing playing, at 33 s, and has the engine refuse: only what that refusal
/// says is left in the events.
fn refuse_an_exclusive_pick(h: &mut Harness, refusal: &str) {
    h.player.is_playing = false;
    h.player.set_played_position(33.0);
    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );
    // Not `engage_exclusive`: the mode is the pick's to set.
    let (handle, events, _commands) = ExclusiveHandle::for_test();
    h.player.exclusive_handle = Some(handle);
    let refusal = match refusal {
        "lookup" => ExclusiveEvent::DeviceNotFound("gone".into()),
        "open" => ExclusiveEvent::EndpointFailed(EndpointFailure::GoneAtOpen("gone".into())),
        "busy" => ExclusiveEvent::DeviceLocked("busy".into()),
        _ => ExclusiveEvent::FormatUnsupported { stream_id: 7 },
    };
    events.send(refusal).unwrap();
    h.events.lock().unwrap().clear();
    h.player.poll_exclusive_events();
}

/// The page's load awaits a length, playing or not.
#[test]
fn a_pick_refused_before_the_length_answers_the_load() {
    for refusal in REFUSALS {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, false);

        refuse_an_exclusive_pick(&mut h, refusal);

        let events = h.events.lock().unwrap();
        let length = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(..));
        assert!(events.iter().any(length), "{refusal}: {events:?}");
    }
}

/// An exclusive pick with the track paused in shared, or ended. A refusal told there turns
/// exclusive off under a switch that still shows it, and TIDAL's answer loses the place.
#[test]
fn a_pick_refused_while_nothing_plays_waits_for_the_next_play() {
    for (refusal, ended) in REFUSALS
        .into_iter()
        .flat_map(|it| [(it, false), (it, true)])
    {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        if ended {
            h.player.has_track = false;
            h.player.current_track_id = None;
        }

        refuse_an_exclusive_pick(&mut h, refusal);

        let case = format!("{refusal}, ended {ended}");
        assert!(
            h.events.lock().unwrap().is_empty(),
            "{case}: {:?}",
            h.events
        );
        assert!(h.player.is_exclusive_mode, "{case}");
        assert!(
            h.player.exclusive_handle.is_none(),
            "{case}: dead engine kept"
        );
        assert_eq!(h.player.exclusive.stream_id, None, "{case}");
        if !ended {
            h.player.handle_play();
            assert!(h.player.exclusive.stream_id.is_some(), "{case}");
            assert_eq!(h.player.exclusive.last_pos, Some(33.0), "{case}");
        }
    }
}

/// A device that refuses after a Pause never says `paused`: the media keys would keep pausing.
#[test]
fn a_pause_taken_while_the_device_opens_is_told() {
    for (live, told) in [(false, 1), (true, 0)] {
        let mut h = harness();
        let _ends = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.backend_live = live;

        h.player.handle_pause();

        let events = h.events.lock().unwrap();
        let paused =
            |ev: &&PlayerEvent| matches!(ev, PlayerEvent::StateChange(PlaybackState::Paused, _));
        assert_eq!(events.iter().filter(paused).count(), told, "live {live}");
    }
}

/// No bypass output moves the shared counter: a track lost before its first report must not open
/// where the last shared track stood.
#[tokio::test]
async fn a_track_lost_before_its_first_report_does_not_open_where_another_stood() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let _track = ReplayableTrack::set("https://example.invalid/track-2.flac");
    let mut h = harness();
    h.player.set_played_position(100.0);
    let (events, _commands) = engage_exclusive(&mut h);
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    let mut load = load_req(2, "track-2");
    load.resume_policy = ResumePolicy::SdkSeeks;
    let _ = h.player.handle_load(load, false);
    let stream_id = h.player.exclusive.stream_id.unwrap();
    let length = ExclusiveEvent::Duration {
        stream_id,
        secs: 200.0,
    };
    let lost = ExclusiveEvent::EndpointFailed(EndpointFailure::Lost("unplugged".into()));
    for event in [length, lost] {
        events.send(event).unwrap();
    }
    h.player.poll_exclusive_events();

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );
    h.player.handle_play();

    assert_eq!(h.player.exclusive.last_pos, Some(0.0));
}

/// Exclusive or ASIO left while no device can open yet: nothing is tried, or said, before a Play.
/// The track keeps its place, and each Play tries again. Ended, it would be lost to the listener.
#[test]
fn a_released_track_that_shared_output_refuses_waits_for_the_next_play() {
    for via in [Bypass::Exclusive, Bypass::Asio] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        h.player.is_exclusive_mode = via == Bypass::Exclusive;
        h.player.is_asio_mode = via == Bypass::Asio;
        h.player.has_track = false;
        h.player.is_playing = false;
        h.player.slot_mut(via).last_pos = Some(26.0);

        h.player.handle_set_audio_device(
            NO_SUCH_DEVICE_A.to_string(),
            crate::player::OutputMode::Shared,
        );
        assert!(h.events.lock().unwrap().is_empty(), "{:?}", h.events);
        h.player.handle_play();
        h.player.handle_play();

        let events = h.events.lock().unwrap();
        let ended = |ev: &PlayerEvent| matches!(ev, PlayerEvent::MediaError { .. });
        assert!(!events.iter().any(ended), "{events:?}");
        let tried = |ev: &&PlayerEvent| {
            matches!(ev, PlayerEvent::DeviceError(DeviceErrorKind::Disconnected))
        };
        assert_eq!(events.iter().filter(tried).count(), 2, "{events:?}");
        assert_eq!(h.player.effective_position(), 26.0, "{via:?}");
    }
}

/// The list without the device can beat the loss to TIDAL, which leaves exclusive with no output
/// to open. A told error gets a STOP, and the track comes back at 0:00 in shared.
#[test]
fn a_paused_track_left_with_no_output_waits_for_the_play() {
    use crate::player::OutputMode::{Exclusive, Shared};
    for back_to in [Exclusive, Shared] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        h.player.is_exclusive_mode = true;
        h.player.is_playing = false;
        h.player.exclusive.last_pos = Some(26.0);

        for (device, mode) in [
            (NO_SUCH_DEVICE_B, Shared),
            (NO_SUCH_DEVICE_A, Shared),
            (NO_SUCH_DEVICE_A, back_to),
        ] {
            h.player.handle_set_audio_device(device.to_string(), mode);
        }

        assert!(h.events.lock().unwrap().is_empty(), "{:?}", h.events);
        assert_eq!(h.player.exclusive.stream_id, None, "opened before the Play");
        h.player.handle_play();
        let place = match back_to {
            Exclusive => h.player.exclusive.last_pos.unwrap(),
            _ => h.player.effective_position(),
        };
        assert_eq!(place, 26.0, "{back_to:?}");
    }
}

/// Shared output lost in play, with no other: TIDAL picks the default by itself, then the listener
/// tries a Play. A `NotFound` told at the pick makes TIDAL stop the track.
#[test]
fn a_shared_track_left_with_no_output_speaks_at_the_play_alone() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);
    h.player.buffer_load_gen = Some(0);
    h.player.set_played_position(33.0);
    h.player.handle_device_lost();
    h.events.lock().unwrap().clear();

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Shared,
    );
    assert!(h.events.lock().unwrap().is_empty(), "{:?}", h.events);
    h.player.handle_play();

    let told = |ev: &&PlayerEvent| matches!(ev, PlayerEvent::DeviceError(_));
    let lost =
        |ev: &PlayerEvent| matches!(ev, PlayerEvent::DeviceError(DeviceErrorKind::Disconnected));
    let events = h.events.lock().unwrap();
    assert_eq!(events.iter().filter(told).count(), 1, "{events:?}");
    assert!(events.iter().any(lost), "{events:?}");
    drop(events);
    assert_eq!(last_state(&h.events), Some(PlaybackState::Paused));
    assert!(!h.player.is_playing);
    assert_eq!(h.player.effective_position(), 33.0);
}

/// With the device away, no decoder takes a seek: the next Play starts from it, 0:00 included, and
/// the end that was draining must not end the track. A seek past the end moves nothing.
#[test]
fn a_seek_with_the_shared_output_lost_is_where_the_next_play_starts() {
    for (target, lands, stored, ending) in [
        (120.0, 120.0, Some(120.0), false),
        // The store keeps no position this close to the start.
        (0.0, 0.0, None, false),
        (200.0, 33.0, Some(33.0), true),
    ] {
        let mut h = harness();
        let _slot = hold_a_dash_track(&mut h);
        h.player.current_duration = 200.0;
        h.player.set_played_position(33.0);
        h.player.pending_complete = true;
        h.player.resume_store.set("track-1", 50.0);
        h.player.handle_device_lost();
        h.player.handle_set_audio_device(
            NO_SUCH_DEVICE_A.to_string(),
            crate::player::OutputMode::Shared,
        );
        h.events.lock().unwrap().clear();

        h.player.handle_seek(target);

        let answered =
            |ev: &PlayerEvent| matches!(ev, PlayerEvent::TimeUpdate(at, _) if *at == lands);
        assert!(h.events.lock().unwrap().iter().any(answered), "{target}");
        assert_eq!(h.player.pending_complete, ending, "{target}");
        assert_eq!(h.player.resume_store.get("track-1"), stored, "{target}");
        h.player.handle_play();
        assert_eq!(h.player.effective_position(), lands, "{target}");
    }
}

/// A loss stops nothing at TIDAL: a seek in flight when the pick is refused still waits for its
/// answer, and the progress bar with it.
#[test]
fn a_seek_cut_by_a_pick_with_no_output_is_answered() {
    let mut h = harness();
    let _slot = hold_a_dash_track(&mut h);
    h.player.set_played_position(33.0);
    h.player.seeking = true;
    h.player.seek_target = Some(90.0);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Shared,
    );

    assert!(!h.player.seeking);
    let events = h.events.lock().unwrap();
    let error = |ev: &PlayerEvent| matches!(ev, PlayerEvent::DeviceError(_));
    let states = events
        .iter()
        .filter(|ev| matches!(ev, PlayerEvent::StateChange(PlaybackState::Paused, _)));
    assert!(events.iter().any(error), "{events:?}");
    // The last word: the pause says the same position before it.
    assert!(
        matches!(events.last(), Some(PlayerEvent::TimeUpdate(at, _)) if *at == 33.0),
        "{events:?}"
    );
    assert_eq!(
        states.count(),
        2,
        "the pause, then the seek's end: {events:?}"
    );
}

/// A Play with the device still away. TIDAL stops the track on `NotFound`, which is for a load; on
/// a loss it keeps the track, and the next Play finds it in its place.
#[test]
fn a_device_gone_at_open_keeps_only_a_track_whose_length_was_told() {
    let at_init = || ExclusiveEvent::EndpointFailed(EndpointFailure::GoneAtOpen("gone".into()));
    // ALSA looks the card up again at each open.
    let at_lookup = || ExclusiveEvent::DeviceNotFound("gone".into());
    for (announced, gone, told) in [
        (true, at_init(), DeviceErrorKind::Disconnected),
        (true, at_lookup(), DeviceErrorKind::Disconnected),
        (false, at_init(), DeviceErrorKind::NotFound),
        (false, at_lookup(), DeviceErrorKind::NotFound),
    ] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, announced);
        let (events, _commands) = engage_exclusive(&mut h);
        h.player.exclusive.stream_id = Some(7);
        h.player.exclusive.last_pos = Some(26.0);
        events.send(gone).unwrap();

        h.player.poll_exclusive_events();

        let heard = h.events.lock().unwrap();
        let errors: Vec<_> = heard
            .iter()
            .filter_map(|ev| match ev {
                PlayerEvent::DeviceError(kind) => Some(*kind),
                _ => None,
            })
            .collect();
        assert_eq!(errors, [told], "announced {announced}");
        assert!(!h.player.is_playing);
        let kept = matches!(
            h.player.held(),
            crate::player::thread::device::Held::Track(_)
        );
        assert_eq!(kept, announced);
        assert_eq!(h.player.last_bypass_position(), Some(26.0));
    }
}

/// TIDAL's button shows a Play from the click, and its player drops a `paused` that follows no
/// `active`: the next click would pause. A newer load on its way would take that `active` for its own.
#[test]
fn a_play_no_output_takes_is_told_active_unless_live_or_replaced() {
    for (exclusive, live, replaced) in [
        (true, false, false),
        (true, true, false),
        (true, false, true),
        (false, false, false),
    ] {
        let mut h = harness();
        let _slot = hold_a_landed_track(&mut h, true);
        if exclusive {
            let (events, _commands) = engage_exclusive(&mut h);
            h.player.exclusive.stream_id = Some(7);
            h.player.backend_live = live;
            h.player.loading_gen = replaced.then_some(9);
            let gone = EndpointFailure::GoneAtOpen("gone".into());
            events.send(ExclusiveEvent::EndpointFailed(gone)).unwrap();
            h.player.poll_exclusive_events();
        } else {
            h.player.has_track = false;
            h.player.is_playing = false;
            h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
            h.player.handle_play();
        }

        let stamps = state_stamps(&h.events);
        let states: Vec<_> = stamps.into_iter().map(|(state, _)| state).collect();
        let told: &[_] = if live || replaced {
            &[PlaybackState::Paused]
        } else {
            &[PlaybackState::Active, PlaybackState::Paused]
        };
        assert_eq!(
            states, told,
            "exclusive {exclusive}, live {live}, replaced {replaced}"
        );
    }
}

/// A Play taken while an ASIO driver drains starts nothing itself: the switch parked behind that
/// driver does. Left waiting for the next Play, the track would stay silent.
#[test]
fn a_released_track_starts_with_the_switch_that_owes_it_a_play() {
    let mut h = harness();
    let _slot = hold_a_landed_track(&mut h, true);
    h.player.has_track = false;
    h.player.is_playing = true;

    h.player.apply_device_switch(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(h.player.exclusive.stream_id.is_some() && h.player.is_playing);
}

/// The page's load awaits a length. A DASH track that exclusive refuses before sending one goes
/// to shared, where the length is read from the bytes in memory. Refused there too, the device was
/// not ready: the track is not marked as one exclusive cannot play.
#[test]
fn a_dash_track_exclusive_refuses_goes_to_shared_with_its_length() {
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let wav = wav_s16_mono(8_000, &[0; 4_000]);
    h.player.current_buffer = Some(crate::player::buffer::RamBuffer::from_complete(wav));
    h.player.is_exclusive_mode = true;
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    h.player.duration_announced = false;
    h.player.exclusive.skip_track = h.player.current_track_id.clone();

    let refusal = DeviceErrorKind::ExclusiveFormatUnsupported;
    h.player.fall_back(Bypass::Exclusive, refusal);
    assert_eq!(h.player.exclusive.skip_track, None);

    let events = h.events.lock().unwrap();
    let length = |ev: &PlayerEvent| matches!(ev, PlayerEvent::Duration(d, ..) if *d == 0.5);
    assert!(events.iter().any(length), "{events:?}");
    let ended = |ev: &PlayerEvent| matches!(ev, PlayerEvent::MediaError { .. });
    assert!(!events.iter().any(ended), "{events:?}");
    // The shared open, which this device refuses too.
    let tried =
        |ev: &PlayerEvent| matches!(ev, PlayerEvent::DeviceError(DeviceErrorKind::Disconnected));
    assert!(events.iter().any(tried), "{events:?}");
}

/// The page still shows its mode after one refused track, and picks nothing again.
#[tokio::test]
async fn the_next_load_takes_back_the_output_that_refused_a_track() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let _slot = CurrentTrackSlot::clear();
    let mut h = harness();
    let (events, _commands) = engage_exclusive(&mut h);
    h.player.exclusive.stream_id = Some(7);
    h.player.current_device_id = Some(NO_SUCH_DEVICE_A.to_string());
    let refused = ExclusiveEvent::FormatUnsupported { stream_id: 7 };
    events.send(refused).unwrap();
    h.player.poll_exclusive_events();
    assert!(!h.player.is_exclusive_mode);

    let _ = h.player.handle_load(load_req(1, "track-2"), false);

    assert!(h.player.is_exclusive_mode);
}

/// The newer load, asked for again, would lose its Play.
#[test]
fn a_switch_leaves_the_load_of_the_retained_track_in_flight() {
    let mut h = harness();
    let _track = ReplayableTrack::set("https://example.invalid/track-1.flac");
    let (streaming, _writer) = crate::player::buffer::RamBuffer::new_for_test(1_000);
    h.player.current_buffer = Some(streaming);
    let newer = crate::player::thread::retained_track().unwrap().load_gen;
    h.player.buffer_load_gen = Some(newer.wrapping_sub(1));
    h.player.loading_gen = Some(newer);

    h.player.handle_set_audio_device(
        NO_SUCH_DEVICE_A.to_string(),
        crate::player::OutputMode::Exclusive,
    );

    assert!(!replay_requested(&h.events));
    assert_eq!(h.player.loading_gen, Some(newer));
}

/// The SDK must not take a replaced track's length for that of the load it awaits.
#[test]
fn the_length_of_a_replaced_track_is_told_as_held() {
    let mut h = harness();
    h.player.buffer_load_gen = Some(1);
    h.player.loading_gen = Some(9);

    h.player.announce_length(12.0);

    let events = h.events.lock().unwrap();
    assert!(
        matches!(events.as_slice(), [PlayerEvent::HeldDuration(d, ..)] if *d == 12.0),
        "{events:?}"
    );
}

/// The page must not take a replaced track's failure for the newer load's.
#[test]
fn the_decode_failure_of_a_replaced_track_is_not_told() {
    use crate::player::packet_failure::PacketFailure;
    for cause in [PacketFailure::Source, PacketFailure::Network] {
        let mut h = harness();
        h.player.is_exclusive_mode = true;
        h.player.duration_announced = true;
        h.player.loading_gen = Some(9);

        h.player
            .settle_bypass_decode_failure("broken".to_string(), cause);

        let events = h.events.lock().unwrap();
        assert!(
            !events.iter().any(|ev| matches!(
                ev,
                PlayerEvent::MediaError { .. } | PlayerEvent::NetworkLost { .. }
            )),
            "{events:?}"
        );
    }
}
