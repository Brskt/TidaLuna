//! Tests for `src/player/thread/transport.rs`, attached to it by `#[path]`. The player of the
//! shared `harness` fixture also drives `poll_playback`, which lives in the sibling `playback`
//! module.

use super::{PlayAction, decide_play};
use crate::player::thread::harness::{
    Callback, driven, fault_flag, harness, held_count, last_state, load_req, local_stop,
};
use crate::player::thread::{DecodeCommand, DecodeEvent};
use crate::player::{DeviceErrorKind, PlaybackState, PlayerCommand, PlayerEvent};
use std::sync::atomic::AtomicBool;
use std::sync::atomic::Ordering::Relaxed;
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

/// A device lost under playback, named or the last default, pauses, reports it once and hands the
/// page the new list; reopening it would answer a `devicenotfound` the official app never shows.
/// Its fault goes with the stream, or the next tick reports again.
#[test]
fn a_lost_device_pauses_reports_once_and_lists_the_devices_again() {
    use crate::player::thread::output::{STREAM_ERR_DEFAULT_GONE, STREAM_ERR_DEVICE_LOST};
    for (is_default, fault) in [
        (false, STREAM_ERR_DEVICE_LOST),
        (true, STREAM_ERR_DEFAULT_GONE),
    ] {
        let mut h = harness();
        if !is_default {
            h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());
        }
        h.player.output_is_default = is_default;
        h.player.default_output_present = || false;
        h.player.cpal_stream_error = fault_flag(fault);

        h.player.poll_playback();

        let events = h.events.lock().unwrap();
        let errors: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, PlayerEvent::DeviceError(_)))
            .collect();
        assert!(
            matches!(
                errors[..],
                [PlayerEvent::DeviceError(DeviceErrorKind::Disconnected)]
            ),
            "default {is_default}: the page did not hear exactly one NPD01: {errors:?}"
        );
        let disconnected = events
            .iter()
            .position(|e| matches!(e, PlayerEvent::DeviceError(_)));
        let listed = events
            .iter()
            .position(|e| matches!(e, PlayerEvent::AudioDevices(_)));
        assert!(
            listed > disconnected,
            "default {is_default}: the page was not handed the list without the device"
        );
        drop(events);
        assert_eq!(
            last_state(&h.events),
            Some(PlaybackState::Paused),
            "default {is_default}: playback went on without its device"
        );
        assert!(
            h.player.cpal_stream_error.is_none(),
            "default {is_default}: the dead stream's fault outlived it"
        );
    }
}

/// A lost output with a default still listed reopens on its own, and nobody asked: one that
/// will not open yet reads as the loss alone, paused, never as playing on no stream.
#[test]
fn a_reopen_that_fails_after_a_loss_reports_the_loss_once_and_pauses() {
    use crate::player::thread::output::{STREAM_ERR_DEFAULT_GONE, STREAM_ERR_DEVICE_LOST};
    for fault in [STREAM_ERR_DEVICE_LOST, STREAM_ERR_DEFAULT_GONE] {
        let mut h = harness();
        h.player.current_buffer =
            Some(crate::player::buffer::RamBuffer::from_complete(vec![0; 16]));
        // Listed when checked, unopenable by the open: an absent named device resolves to nothing.
        h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());
        h.player.output_is_default = true;
        h.player.default_output_present = || true;
        h.player.cpal_stream_error = fault_flag(fault);

        h.player.poll_playback();

        let events = h.events.lock().unwrap();
        let errors: Vec<_> = events
            .iter()
            .filter(|e| matches!(e, PlayerEvent::DeviceError(_)))
            .collect();
        assert!(
            matches!(
                errors[..],
                [PlayerEvent::DeviceError(DeviceErrorKind::Disconnected)]
            ),
            "fault {fault}: the page did not hear the loss alone: {errors:?}"
        );
        drop(events);
        assert!(!h.player.is_playing, "fault {fault}: playing on no stream");
        assert_eq!(
            last_state(&h.events),
            Some(PlaybackState::Paused),
            "fault {fault}: the page still reads playing"
        );
    }
}

/// A stop says `stopped` alone, as the official engine's does: a `paused` after the SDK's reset
/// rewrites its IDLE, and the next Play is refused with "No active player" instead of reloading.
#[test]
fn a_stop_announces_stopped_alone_whether_playing_or_paused() {
    for playing in [true, false] {
        let mut h = harness();
        h.player.is_playing = playing;

        h.player.handle_stop(5);

        let events = h.events.lock().unwrap();
        assert!(
            matches!(
                &events[..],
                [PlayerEvent::StateChange(PlaybackState::Stopped, 5)]
            ),
            "a stop (playing: {playing}) said more than `stopped`: {events:?}"
        );
    }
}

/// Two requesters can send in the opposite order to their mints: a stop dequeued after a newer
/// load must leave that load's owner on what follows, its own `stopped` alone speaking for the
/// music it ended.
#[tokio::test]
async fn a_stop_overtaken_by_a_newer_load_leaves_that_loads_owner() {
    use crate::player::LoadOrigin::{Connect, Local};
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    let stop_gen = crate::player::begin_load(Local);
    crate::player::begin_load(Connect);
    h.player.event_owner.set(Connect);

    h.player.handle_command(PlayerCommand::Stop(
        3,
        crate::player::StopOwners::of(Local, Local, stop_gen),
    ));

    let after = h.player.event_owner.get();
    crate::player::begin_load(Local);
    assert_eq!(
        after, Connect,
        "the stale stop took the newer load's events"
    );
}

/// A load in flight wins even when a retained source also exists.
#[test]
fn a_play_follows_the_live_track_then_the_load_then_the_retained_source() {
    for (has_track, loading_gen, retained, expected) in [
        (true, None, false, PlayAction::Resume),
        (true, Some(7), true, PlayAction::Resume),
        (false, Some(7), true, PlayAction::DeferTo(7)),
        (false, Some(3), false, PlayAction::DeferTo(3)),
        (false, None, true, PlayAction::ReArm),
        (false, None, false, PlayAction::Ignore),
    ] {
        assert_eq!(
            decide_play(has_track, loading_gen, retained),
            expected,
            "decide_play({has_track}, {loading_gen:?}, {retained})"
        );
    }
}

/// A refused seek moved nothing, and decoding runs a ring ahead of the speakers. Persisting
/// what the decoder reported would store that lead as if it had been heard, and rebasing the
/// played counter on it would teleport the position by the same amount.
#[test]
fn a_refused_seek_persists_what_was_played_not_what_was_decoded() {
    let mut h = harness();
    h.player.is_playing = false;
    h.player.sample_rate = 1;
    h.player.channels = 1;
    h.player.played_samples.store(30, Relaxed);
    h.player.decoded_samples.store(32, Relaxed);

    h.player.handle_seek(120.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 32.0,
            refused: true,
        })
        .unwrap();
    h.player.poll_playback();

    assert_eq!(h.player.resume_store.get("track-1"), Some(30.0));
    assert_eq!(
        h.player.played_samples.load(Relaxed),
        30,
        "a refusal flushed no ring, so there is nothing to rebase onto"
    );
}

/// The tick that reports a landing returns early on a paused stream: the settle has to carry
/// the position itself. Without it the bar keeps the target `handle_seek` announced, for as long
/// as the pause lasts. Both bypass backends already answer this way.
#[test]
fn a_seek_answered_while_paused_reports_the_landing() {
    let mut h = harness();
    h.player.is_playing = false;
    h.player.sample_rate = 1;
    h.player.channels = 1;
    h.player.played_samples.store(30, Relaxed);
    h.player.decoded_samples.store(32, Relaxed);

    h.player.handle_seek(120.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 32.0,
            refused: true,
        })
        .unwrap();
    h.player.poll_playback();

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
        vec![120.0, 30.0],
        "the announced target is owed the position the seek actually settled on"
    );
}

/// `stop_decode` joins the decode thread on the player thread. A decoder parked in a starved
/// read answers no command; the stop has to carry the retire signal, or the join waits with
/// it. Asserting the flag before the join keeps a regression a failure rather than a hang.
#[test]
fn stopping_the_decoder_retires_its_reader() {
    let mut h = harness();
    // Held for the test: dropping the writer cancels the buffer, which would free the reader
    // for a different reason than the one under test.
    let (buffer, _writer) = crate::player::buffer::RamBuffer::new_for_test(1024);
    let cancel = Arc::new(AtomicBool::new(false));
    let mut reader = buffer.clone().with_reader_cancel(cancel.clone());
    h.player.current_buffer = Some(buffer);
    h.player.decode_reader_cancel = Some(cancel.clone());

    let reading = std::thread::spawn(move || {
        let mut sink = [0u8; 64];
        std::io::Read::read(&mut reader, &mut sink)
    });
    // Let it reach the wait: signalling before the read starts proves nothing about waking a
    // parked reader.
    std::thread::sleep(std::time::Duration::from_millis(50));

    h.player.stop_decode();

    assert!(
        cancel.load(Relaxed),
        "a stop that does not retire the reader leaves the join waiting on the network"
    );
    let outcome = reading.join().expect("the reader thread must not panic");
    assert_eq!(
        outcome
            .expect_err("a retired reader reports instead of returning bytes")
            .kind(),
        std::io::ErrorKind::Other,
        "never Interrupted: symphonia's read_buf_exact retries that kind forever"
    );
}

/// A decoder resumed before its answer is read runs on, and a played count rebased there leads
/// the audio for the whole track.
#[test]
fn a_repositioned_decoder_is_resumed_only_by_its_answer() {
    let mut h = harness();
    let (tx, rx) = mpsc::channel();
    h.player.decode_cmd_tx = Some(tx);
    h.player.is_playing = true;

    h.player.send_reposition(60.0);
    h.player.start_playback();
    assert!(matches!(rx.try_recv(), Ok(DecodeCommand::Seek(..))));
    assert!(rx.try_recv().is_err(), "resumed ahead of the answer");

    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 60.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();
    assert!(matches!(rx.try_recv(), Ok(DecodeCommand::Resume)));
}

/// An output change before the answer must not restart the track at 0, nor may one that fails:
/// with the decoder gone, the next Play rebuilds from what the player still holds.
#[test]
fn an_unanswered_reposition_survives_a_refused_rebuild() {
    let mut h = harness();
    h.player.is_playing = false;
    h.player.sample_rate = 1;
    h.player.channels = 1;
    h.player.current_buffer = Some(crate::player::buffer::RamBuffer::from_complete(vec![0; 16]));
    h.player.current_device_id = Some("Speakers (Gone DAC)".to_string());

    h.player.send_reposition(90.0);
    assert_eq!(
        h.player.effective_position(),
        90.0,
        "what a rebuild opens at"
    );
    h.player.recover_audio_device();

    assert_eq!(
        h.player.effective_position(),
        90.0,
        "what the next Play opens at"
    );
}

/// Two seeks in flight: `SeekComplete` used to carry no identity, and the stale first answer
/// could settle the pin and persist its own position over the seek still being awaited.
#[test]
fn a_superseded_seek_answer_settles_nothing() {
    let mut h = harness();
    // Paused, where the periodic tick cannot quietly correct the stored position.
    h.player.is_playing = false;

    h.player.handle_seek(30.0);
    let superseded = h.player.seek_ack_gen;
    h.player.handle_seek(120.0);

    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: superseded,
            position: 30.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert!(
        h.player.seeking,
        "the pin belongs to the seek still in flight, not to the one that just answered"
    );
    assert_eq!(h.player.seek_target, Some(120.0));
    assert_eq!(
        h.player.resume_store.get("track-1"),
        None,
        "a superseded answer's position must never become the resume point"
    );

    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 120.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert!(!h.player.seeking);
    assert_eq!(
        h.player.resume_store.get("track-1"),
        Some(120.0),
        "the awaited answer is the one that settles and persists"
    );
}

#[test]
fn a_seek_settled_after_a_stop_keeps_the_stopped_state() {
    let mut h = harness();

    h.player.handle_stop(0);
    h.player.handle_seek(30.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 30.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Stopped),
        "a stop retains the pipeline, so it reads as a pause unless the state is carried"
    );
}

#[test]
fn a_seek_queued_behind_a_load_persists_nothing() {
    let mut h = harness();

    // No pipeline and no retained track: the seek can only wait for a load, and that load
    // may never land.
    h.player.decode_cmd_tx = None;
    h.player.has_track = false;

    h.player.handle_seek(120.0);

    assert_eq!(
        h.player.pending_resume_seek,
        Some(120.0),
        "with a load still to come the seek is queued rather than refused"
    );
    assert_eq!(
        h.player.resume_store.get("track-1"),
        None,
        "a queued seek is not an accepted one: persisting it would resume at a position \
         playback never reached if the load never arrives"
    );
}

/// No decoder, and a load handled but not settled yet. The target waits for a respawn that skips
/// `handle_load`, and cannot be what answers. The counter is set apart from the target, keeping
/// the answer from being a constant.
#[test]
fn a_seek_queued_behind_a_load_answers_the_played_position() {
    let mut h = harness();
    h.player.decode_cmd_tx = None;
    h.player.loading_gen = Some(7);
    h.player.sample_rate = 1;
    h.player.channels = 1;
    h.player.played_samples.store(30, Relaxed);

    h.player.handle_seek(120.0);

    assert_eq!(
        h.player.pending_resume_seek,
        Some(120.0),
        "the intention outlives the refusal: a respawn that skips a load reads this slot"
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
        vec![30.0],
        "answering with the queued target would confirm a jump no decoder made"
    );
}

/// A click on the bar reaches the thread ahead of the `Load` it is for, with the outgoing track's
/// pipeline still up: seeking that one would lose the click without a word.
#[tokio::test]
async fn a_seek_made_while_a_load_fetches_opens_that_load_there() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let (_tx, cmd_rx) = mpsc::channel();
    let events = Arc::new(Mutex::new(Vec::new()));
    let sink = events.clone();
    let callback: Callback = Box::new(move |ev| sink.lock().unwrap().push(ev));
    let mut h = driven(cmd_rx, callback);
    let load_gen = crate::player::begin_load(crate::player::LoadOrigin::Local);
    h.player.handle_load_started(load_gen);

    h.player.handle_seek(120.0);
    assert!(
        !h.decode_cmds
            .try_iter()
            .any(|cmd| matches!(cmd, DecodeCommand::Seek(..))),
        "the outgoing track was moved too"
    );
    h.player.handle_load(load_req(2, "track-2"), false);

    assert!(
        events
            .lock()
            .unwrap()
            .iter()
            .any(|ev| matches!(ev, PlayerEvent::StartPosition(at, _) if *at == 120.0))
    );
}

/// A stop bars the load under way: a Play after it that waits for that load is lost, and a
/// re-arm under that load's stamp is refused. The track still held is not the page's any more.
#[tokio::test]
async fn a_play_after_a_stop_during_a_load_re_arms_from_the_stop() {
    use crate::player::LoadOrigin::Local;
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let held_gen = crate::player::begin_load(Local);
    let load_gen = crate::player::begin_load(Local);
    let _slot = crate::state::current_track_fixture::CurrentTrackSlot::holding(
        crate::state::RetainedTrack {
            track: crate::state::TrackInfo {
                url: "https://example.invalid/loading.flac".to_string(),
                key: String::new(),
                format: "flac".to_string(),
                product_id: None,
                gains: crate::player::normalization::TrackGains::UNITY,
            },
            load_gen,
        },
    );
    let mut h = harness();
    h.player.buffer_load_gen = Some(held_gen);
    h.player.handle_load_started(load_gen);

    let stop_gen = crate::player::begin_load(Local);
    h.player.handle_command(PlayerCommand::Stop(
        3,
        crate::player::StopOwners::of(Local, Local, stop_gen),
    ));
    h.player.handle_command(PlayerCommand::Play);

    let events = h.events.lock().unwrap();
    assert!(
        events.iter().any(|ev| matches!(
            ev,
            PlayerEvent::ReplayRequest { expected_gen, play: true, .. } if *expected_gen == stop_gen
        )),
        "the Play was lost: {events:?}"
    );
}

/// Left to the load's auto-play, the track started under the listener's pause.
#[tokio::test]
async fn a_pause_made_while_a_track_is_fetched_holds_its_load() {
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let load_gen = crate::player::begin_load(crate::player::LoadOrigin::Local);
    let mut h = harness();

    h.player.handle_load_started(load_gen);
    h.player.handle_command(PlayerCommand::Pause);
    assert!(
        h.player.paused_while_fetched(load_gen),
        "the pause was lost"
    );
}

#[test]
fn a_seek_onto_a_dead_pipeline_puts_the_real_position_back() {
    let mut h = harness();

    // A fatal decode error nulls the sender while the track keeps draining, and no load
    // is coming to apply a queued position.
    h.player.decode_cmd_tx = None;

    h.player.handle_seek(120.0);

    assert!(
        !h.player.seeking,
        "no decoder can answer: nothing may claim a seek is in flight"
    );
    assert_eq!(
        h.player.pending_resume_seek, None,
        "queuing here is a lie: the next load overwrites the queue"
    );
    assert_eq!(
        h.player.resume_store.get("track-1"),
        None,
        "handle_seek persists the target before it knows the seek can happen; a refused \
         seek must not survive into the next cold start"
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
        vec![0.0],
        "the UI's optimistic jump has to be corrected, not left standing"
    );
}

#[test]
fn a_seek_settled_before_the_first_play_announces_ready() {
    let mut h = harness();

    // A fresh load announced Ready and was never played; the SDK seeks before the first
    // play (boombox applies assetPosition after the load).
    h.player.is_playing = false;

    h.player.handle_seek(30.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 30.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Ready),
        "a track that never started is Ready; Paused would claim it had been playing"
    );
}

#[test]
fn a_seek_settled_after_a_pause_before_the_first_play_keeps_paused() {
    let mut h = harness();

    // Paused without ever having played, and that pause was announced. The seek that
    // interrupts it must put Paused back; restoring the load's Ready would erase it.
    h.player.is_playing = false;
    h.player.handle_pause();

    h.player.handle_seek(30.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 30.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Paused),
        "a settled seek restores what it interrupted, and that was an explicit pause"
    );
}

#[test]
fn a_decode_error_while_paused_reaches_a_terminal_state() {
    let mut h = harness();

    // The shape that defers its terminal state to the drain path: EOF already reported and
    // audio already played. Paused, that path never runs.
    h.player.pending_complete = true;
    h.player.played_samples.store(1_000, Relaxed);
    h.player.handle_pause();

    h.decode_events
        .send(DecodeEvent::Error("decode fatal".to_string()))
        .unwrap();
    h.player.poll_playback();

    assert!(!h.player.has_track, "the settle tears the pipeline down");
    assert_eq!(
        last_state(&h.events),
        Some(PlaybackState::Stopped),
        "a media error with no terminal state behind it leaves the transport reading paused"
    );
}

#[test]
fn a_seek_in_flight_holds_off_the_drain() {
    let mut h = harness();

    // Decode reported EOF, and the seek's mute has frozen the played count since.
    h.player.pending_complete = true;
    h.player.played_samples.store(100, Relaxed);
    held_count(&mut h.player, 100);
    h.player.handle_seek(30.0);
    h.player.poll_playback();

    assert!(
        h.player.has_track,
        "a played count frozen by the mute is not a drained ring"
    );
}

#[test]
fn retiring_the_decoder_clears_a_pending_seek() {
    let mut h = harness();

    h.player.handle_seek(30.0);
    assert!(h.player.seeking);

    h.player.stop_decode();

    assert!(!h.player.seeking, "no decoder is left to answer that seek");
    assert_eq!(h.player.seek_target, None);
}

#[test]
fn a_fatal_error_during_a_seek_settles_instead_of_stranding_it() {
    let mut h = harness();

    // The shape that ordinarily defers its terminal state to the drain path.
    h.player.pending_complete = true;
    h.player.played_samples.store(1_000, Relaxed);
    h.player.handle_seek(30.0);

    h.decode_events
        .send(DecodeEvent::Error("decode fatal".to_string()))
        .unwrap();
    h.player.poll_playback();

    assert!(!h.player.seeking, "a dead decoder never answers the seek");
    assert!(!h.player.has_track);
}

#[test]
fn a_seek_after_a_deferred_decode_error_still_lets_the_track_finish() {
    let mut h = harness();

    // Audio already played: the settle hands the terminal state to the drain rather than
    // firing now. The decode thread has exited regardless.
    h.player.pending_complete = true;
    h.player.played_samples.store(1_000, Relaxed);
    h.decode_events
        .send(DecodeEvent::Error("decode fatal".to_string()))
        .unwrap();
    h.player.poll_playback();

    assert!(h.player.has_track, "the terminal state waits on the drain");
    assert!(
        h.player.decode_cmd_tx.is_none(),
        "the thread that reported the error is already gone"
    );

    // A seek landing in that window must not arm the guard the drain reads.
    h.player.handle_seek(30.0);
    assert!(!h.player.seeking, "nothing is left to answer that seek");

    held_count(&mut h.player, 1_000);
    h.player.poll_playback();
    assert!(
        !h.player.has_track,
        "the drain completes rather than stranding the track"
    );
}

#[test]
fn a_completed_track_leaves_no_decoder_behind() {
    let mut h = harness();

    // The ring has drained: decode reported EOF and the played count stopped moving.
    h.player.pending_complete = true;
    h.player.played_samples.store(100, Relaxed);
    held_count(&mut h.player, 100);
    h.player.poll_playback();

    assert!(!h.player.has_track, "the drain commits the completion");
    assert!(
        h.player.decode_cmd_tx.is_none(),
        "a decoder parked at EOF outlives the track unless completion retires it"
    );
}

#[test]
fn a_seek_reviving_a_parked_decoder_disarms_the_pending_completion() {
    let mut h = harness();

    // What the decode thread parking at EOF leaves behind: the completion is armed, and
    // the seek that follows brings the stream back to life.
    h.player.pending_complete = true;
    h.player.handle_seek(30.0);
    h.decode_events
        .send(DecodeEvent::SeekComplete {
            gen_id: h.player.seek_ack_gen,
            position: 30.0,
            refused: false,
        })
        .unwrap();
    h.player.poll_playback();

    assert!(
        !h.player.pending_complete,
        "a revived stream read as draining reports Completed on the first frozen played count"
    );
}

#[test]
fn decode_reaching_eof_while_paused_keeps_the_resume_position() {
    let mut h = harness();

    h.player.resume_store.set("track-1", 42.0);
    h.player.handle_pause();

    h.decode_events.send(DecodeEvent::Finished).unwrap();
    h.player.poll_playback();

    assert_eq!(
        h.player.resume_store.get("track-1"),
        Some(42.0),
        "the decoder reaches EOF a ring buffer ahead of the audio, so its EOF is not the \
         listener's"
    );
}

/// A page that ends stops its track, which stays retained and resumable. The page that follows
/// presses Play for the track ITS queue names, and a resume of the retained one would play a track
/// nothing on screen names until that page's own load replaced it.
#[test]
fn a_play_after_the_page_that_loaded_the_track_ended_resumes_nothing() {
    let mut h = harness();

    h.player
        .handle_command(PlayerCommand::Stop(1, local_stop()));
    h.player.handle_command(PlayerCommand::Orphan);
    h.events.lock().unwrap().clear();
    h.player.handle_play();

    assert!(!h.player.is_playing, "the retained track was resumed");
    assert_ne!(last_state(&h.events), Some(PlaybackState::Active));
}

/// The control of the test above: the same stop and play, with the page still there.
#[test]
fn a_play_after_a_stop_resumes_the_retained_track() {
    let mut h = harness();

    h.player
        .handle_command(PlayerCommand::Stop(1, local_stop()));
    h.player.handle_play();

    assert!(h.player.is_playing);
    assert_eq!(last_state(&h.events), Some(PlaybackState::Active));
}

/// The intent a stop records for a quality swap's re-assert is the ended page's: a page that
/// loads the same track on boot finds it stopped, as a reload leaves everything.
#[test]
fn the_page_that_follows_finds_the_retained_track_stopped_not_to_be_resumed() {
    let mut h = harness();

    h.player
        .handle_command(PlayerCommand::Stop(1, local_stop()));
    assert!(
        h.player.resume_on_reassert,
        "a stop of a playing track records the intent"
    );
    h.player.handle_command(PlayerCommand::Orphan);

    assert!(!h.player.resume_on_reassert);
}

/// Resumed on this host, the track played under a controller that reported `IDLE` and took no
/// pause.
#[tokio::test]
async fn a_play_on_a_track_the_controller_stopped_asks_the_receiver_for_it() {
    use crate::player::LoadOrigin::{Connect, Local};
    let _serialised = crate::audio::preload::tests::PRELOAD_TESTS.lock().await;
    let mut h = harness();
    h.player
        .handle_command(PlayerCommand::Stop(1, local_stop()));
    h.player.handle_command(PlayerCommand::Abandon);
    h.player.event_owner.set(Connect);

    h.player.handle_play();
    assert!(!h.player.is_playing, "the cast's stopped track was resumed");
    assert!(
        matches!(
            h.events.lock().unwrap().last(),
            Some(PlayerEvent::PlayAbandoned { .. })
        ),
        "the Play was lost"
    );

    h.player.event_owner.set(Local);
    h.player.handle_play();
    assert!(h.player.is_playing, "handed back, the track stayed barred");

    h.player.event_owner.set(Connect);
    h.player.is_playing = false;
    let next = crate::player::begin_load(Connect);
    h.player.handle_load_started(next);
    h.player.handle_play();
    assert!(h.player.is_playing, "the next load left the track barred");
}

/// A clip plays through Chromium: the track must let its device go at once.
#[test]
fn release_frees_the_track_and_emits_stopped() {
    let mut h = harness();
    // What the load behind the harness's track committed.
    h.player
        .set_committed_track(Some(crate::player::track_identity::CommittedTrack {
            id: "track-1".to_string(),
            format: "flac".to_string(),
        }));

    h.player.handle_release(5);

    assert!(!h.player.has_track, "the track is still held");
    assert_eq!(
        *h.player
            .committed_track
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        None,
        "a same-track load would resume a pipeline that is gone"
    );
    // Said once, as Stopped: a `MediaError` or a `Completed` would make TIDAL skip the track.
    let events = h.events.lock().unwrap();
    assert!(
        matches!(
            events.as_slice(),
            [PlayerEvent::StateChange(PlaybackState::Stopped, 5)]
        ),
        "a release speaks once, as Stopped: {events:?}"
    );
}

/// A page that loads the retained track again, by the idempotent branch of `Player::load`, names
/// it: the re-assert lifts the orphaning and, the page being new, resumes nothing by itself. One
/// that names another track than the committed one names nothing of this one's.
#[test]
fn a_reassert_lifts_the_orphaning_only_for_the_committed_track() {
    for (track_id, orphaned) in [("track-1", false), ("another", true)] {
        let mut h = harness();
        h.player
            .handle_command(PlayerCommand::Stop(1, local_stop()));
        h.player.handle_command(PlayerCommand::Orphan);

        h.player.handle_command(PlayerCommand::ReassertResume {
            want_play: false,
            product_id: None,
            track_id: track_id.to_string(),
            read_gen: crate::player::current_gen(),
        });

        assert_eq!(h.player.orphaned, orphaned, "re-assert of {track_id:?}");
        assert!(!h.player.is_playing, "re-assert of {track_id:?} resumed");
    }
}

/// A seek posted while a batch is being handled arrived after every command of that batch: it is
/// applied after them, never folded into a seek of the batch across the commands between them.
#[test]
fn a_seek_posted_mid_batch_lands_after_the_commands_queued_before_it() {
    let (cmd_tx, cmd_rx) = mpsc::channel();
    // The pause announces itself once `run()` has drained the whole batch below.
    let late = Mutex::new(Some(cmd_tx.clone()));
    let callback: Callback = Box::new(move |ev| {
        if matches!(ev, PlayerEvent::StateChange(PlaybackState::Paused, _))
            && let Some(tx) = late.lock().unwrap().take()
        {
            tx.send(PlayerCommand::Seek(20.0)).unwrap();
        }
    });
    for cmd in [
        PlayerCommand::Pause,
        PlayerCommand::Seek(10.0),
        PlayerCommand::Stop(1, local_stop()),
    ] {
        cmd_tx.send(cmd).unwrap();
    }
    drop(cmd_tx);

    let (done_tx, done_rx) = mpsc::channel();
    std::thread::spawn(move || {
        let mut driven = driven(cmd_rx, callback);
        driven.player.run();
        done_tx
            .send(driven.decode_cmds.try_iter().collect::<Vec<_>>())
            .unwrap();
    });
    let sent = done_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("run() returns once every command sender is gone");

    let order: Vec<String> = sent
        .iter()
        .map(|cmd| match cmd {
            DecodeCommand::Seek(time, _) => format!("seek {time}"),
            other => format!("{other:?}"),
        })
        .collect();
    assert_eq!(order, ["Pause", "seek 10", "Pause", "seek 20"]);
}

/// A decoder parked for bytes reads no command: every output's seek has to bring it back.
#[test]
fn a_seek_brings_back_a_decoder_parked_for_bytes() {
    use crate::player::buffer::{RamBuffer, ReadStop};
    let mut h = harness();
    let (buffer, _writer) = RamBuffer::new_for_test(1_000);
    let cancel = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let mut reader = buffer.clone().with_reader_cancel(cancel);
    buffer.start_demuxing();
    let (tx, parked) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let read = std::io::Read::read(&mut reader, &mut [0; 8]);
        let _ = tx.send(read.err().and_then(|e| ReadStop::from_io(&e)));
    });
    while !buffer.is_stalled() {
        std::thread::yield_now();
    }
    h.player.current_buffer = Some(buffer.clone());

    h.player.handle_command(PlayerCommand::Seek(3.0));

    let stopped = parked.recv_timeout(std::time::Duration::from_secs(2));
    buffer.cancel();
    assert_eq!(stopped, Ok(Some(ReadStop::SeekPending)));
}
