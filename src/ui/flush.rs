use crate::app_state::{AppState, exec_js_on_frame, js_ipc_response, with_state};
use crate::bridge::PlayerBridgeEvent;
use crate::player::{DeviceErrorKind, PlaybackState, PlayerEvent};
use cef::*;

pub(crate) struct FlushBatch {
    browser: Option<Browser>,
    player_events: Vec<PlayerBridgeEvent>,
    misc_js: Vec<String>,
}

pub(crate) fn take_flush_batch(state: &mut AppState) -> FlushBatch {
    if let Some((time, seq)) = state.pending_time_update.take() {
        state
            .pending_player_events
            .push(PlayerBridgeEvent::time(time, seq));
    }

    FlushBatch {
        browser: state.browser.clone(),
        player_events: std::mem::take(&mut state.pending_player_events),
        misc_js: std::mem::take(&mut state.pending_misc_js),
    }
}

pub(crate) fn run_flush_batch(batch: FlushBatch) {
    let frame = batch.browser.as_ref().and_then(|b| b.main_frame());

    if !batch.player_events.is_empty()
        && let Ok(events_json) = serde_json::to_string(&batch.player_events)
    {
        let js = format!(
            "if (window.__TIDALUNAR_PLAYER_PUSH__) {{ window.__TIDALUNAR_PLAYER_PUSH__({}); }}",
            events_json
        );
        if let Some(ref frame) = frame {
            exec_js_on_frame(frame, &js);
        } else {
            crate::vprintln!(
                "[BRIDGE] flush DROPPED - {}",
                if batch.browser.is_none() {
                    "no browser"
                } else {
                    "no frame"
                }
            );
        }
    }

    if !batch.misc_js.is_empty() {
        let js_batch = batch.misc_js.join(";");
        if let Some(ref frame) = frame {
            exec_js_on_frame(frame, &js_batch);
        }
    }
}

struct PostLockEffects {
    batch: Option<FlushBatch>,
    should_schedule: bool,
    mc: Option<crate::platform::media_controls::OsMediaControls>,
    mc_action: MediaControlAction,
    #[cfg(target_os = "windows")]
    thumbbar_playing: Option<bool>,
}

enum MediaControlAction {
    None,
    SetPlayback(PlaybackState),
    SetMetadata {
        title: String,
        artist: String,
        album: String,
        cover_url: Option<String>,
        duration: Option<f64>,
    },
}

/// What a measured length becomes on arrival: the tag is the measurement's own id, whatever
/// the shared slot happens to say by the time this runs, and the length goes out beside a name
/// only while that slot still names the same track. Reading the slot for the tag was the defect
/// this separates out: the slot answers "which track is announced", never "which track was
/// measured", and the two differ for as long as a load takes to reach the decoder.
///
/// A mismatch publishes nothing rather than publishing with no length: `set_metadata` replaces
/// the whole metadata object, so an empty duration erases one the announced track may already
/// have had. The announced-metadata handler publishes instead, when its own frame lands.
///
/// The measurement returned here is only offered to the slot; `record_measured_duration` owns
/// whether it lands, and turns an untagged one away.
fn settle_measured_duration(
    duration: f64,
    measured: Option<String>,
    announced: Option<&crate::state::TrackMetadata>,
) -> (crate::app_state::MeasuredDuration, MediaControlAction) {
    let action = match announced {
        Some(meta) if crate::ipc::player::same_track(measured.as_deref(), meta.id.as_deref()) => {
            MediaControlAction::SetMetadata {
                title: meta.title.clone(),
                artist: meta.artist.clone(),
                album: meta.album.clone(),
                cover_url: meta.cover_url.clone(),
                duration: Some(duration),
            }
        }
        _ => MediaControlAction::None,
    };
    (
        crate::app_state::MeasuredDuration::new(measured, duration),
        action,
    )
}

fn run_post_lock_effects(mut effects: PostLockEffects) {
    match effects.mc_action {
        MediaControlAction::SetPlayback(st) => {
            if let Some(ref mut mc) = effects.mc {
                mc.set_playback(st);
            }
        }
        MediaControlAction::SetMetadata {
            ref title,
            ref artist,
            ref album,
            ref cover_url,
            duration,
        } => {
            if let Some(ref mut mc) = effects.mc {
                mc.set_metadata(title, artist, album, cover_url.as_deref(), duration);
            }
        }
        MediaControlAction::None => {}
    }

    #[cfg(target_os = "windows")]
    if let Some(playing) = effects.thumbbar_playing {
        crate::platform::thumbbar::set_playing(playing);
    }

    // Put back media_controls
    with_state(|state| {
        if effects.mc.is_some() {
            state.media_controls = effects.mc.take();
        }
    });

    if let Some(batch) = effects.batch {
        run_flush_batch(batch);
    }
    if effects.should_schedule {
        schedule_flush_task();
    }
}

/// `owner`: whose music the event is about, as the player thread emitted it. Read here instead,
/// it is whoever minted last, and a cast's own end would go out as this host's.
pub(crate) fn handle_player_event(event: PlayerEvent, owner: crate::player::LoadOrigin) {
    crate::connect::bridge::forward(&event, owner);

    let effects = with_state(|state| {
        let mut should_flush = true;
        let mut mc_action = MediaControlAction::None;
        #[cfg(target_os = "windows")]
        let mut thumbbar_playing: Option<bool> = None;

        match event {
            PlayerEvent::TimeUpdate(time, seq) => {
                state.pending_time_update = Some((time, seq));
                if time != 0.0 {
                    should_flush = false;
                }
            }
            // A position still pending is the replaced track's: it would trail the new one's start.
            PlayerEvent::StartPosition(time, seq) => {
                state.pending_time_update = None;
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::start_time(time, seq));
            }
            // Everything the Completed arm below does, minus the auto-load: the
            // incoming track is already playing, having been faded in over the
            // outgoing one. Starting it again here would restart it from zero.
            PlayerEvent::CrossfadePromoted(seq, ref track_id) => {
                crate::vprintln!("[BRIDGE] CrossfadePromoted seq={seq} track={track_id:?}");
                // The renderer needs `completed`: it is what makes TIDAL's SDK enter
                // its automatic-transition handler, which then awaits the duration
                // and the active state that follow this event.
                //
                // The OS media controls are deliberately NOT told anything. Nothing
                // stopped (the incoming track has been audible for seconds), and
                // reporting Stopped here made the taskbar and the lock screen blink
                // through a stop the listener never experienced. The `Active` that
                // follows sets them, correctly, to Playing.
                state.pending_player_events.push(PlayerBridgeEvent::state(
                    PlaybackState::Completed.as_str(),
                    seq,
                    owner,
                ));
            }
            PlayerEvent::StateChange(st, seq) => {
                crate::vprintln!("[BRIDGE] StateChange: \"{}\" seq={}", st.as_str(), seq);

                if st == PlaybackState::Completed {
                    let player = state.player.clone();
                    crate::state::rt_handle().spawn(async move {
                        if let Some(next) = crate::audio::preload::take_next_track().await {
                            crate::vprintln!("[AUTO]   Loading preloaded next track");
                            // The id the preload carried. This branch is the advance for
                            // SDK-native tracks, which is every FLAC: nothing re-tags one
                            // afterwards, and untagged its measured length was neither
                            // published nor kept; the track ran its whole life with no
                            // duration in the OS controls. Self-load streams (DASH, and
                            // non-FLAC BTS) advance in the renderer and tag their own load.
                            // The renderer's own queue moving on; `advance` re-checks at the mint
                            // that the load the record was staged under still holds the player.
                            match player.advance(next) {
                                crate::player::Continuation::Started => {}
                                crate::player::Continuation::Superseded => {
                                    crate::vprintln!(
                                        "[AUTO]   Next track dropped: a newer load or a stop took the player"
                                    );
                                }
                            }
                        } else {
                            crate::vprintln!("[AUTO]   No preloaded next track");
                        }
                    });
                }

                mc_action = MediaControlAction::SetPlayback(st);

                #[cfg(target_os = "windows")]
                {
                    thumbbar_playing = Some(matches!(
                        st,
                        PlaybackState::Active | PlaybackState::Seeking | PlaybackState::Idle
                    ));
                }

                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::state(st.as_str(), seq, owner));
            }
            PlayerEvent::Duration(duration, seq, track_id) => {
                // Taken by value to keep the decision below out of the lock, and to record the
                // measurement even under a poisoned one: what the slot says only ever decided
                // whether to publish, never what the length was measured on.
                let announced = match crate::state::CURRENT_METADATA.lock() {
                    Ok(lock) => lock.clone(),
                    Err(e) => {
                        crate::vprintln!("[BRIDGE] CURRENT_METADATA lock poisoned: {e}");
                        None
                    }
                };
                let product = track_id.clone();
                let (measured, action) =
                    settle_measured_duration(duration, track_id, announced.as_ref());
                state.record_measured_duration(measured);
                mc_action = action;

                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::duration(duration, seq, product));
            }
            PlayerEvent::AudioDevices(devices, req_id) => {
                if let Ok(json_devices) = serde_json::to_string(&devices) {
                    if let Some(id) = req_id {
                        state
                            .pending_misc_js
                            .push(js_ipc_response(&id, &json_devices));
                    } else {
                        state
                            .pending_player_events
                            .push(PlayerBridgeEvent::devices(serde_json::json!(devices)));
                    }
                }
            }
            PlayerEvent::MediaFormat {
                codec,
                sample_rate,
                output_sample_rate,
                bit_depth,
                channels,
                bytes,
            } => {
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::media_format(
                        codec,
                        sample_rate,
                        output_sample_rate,
                        bit_depth,
                        channels,
                        bytes,
                    ));
                {
                    let format_json = serde_json::json!({
                        "codec": codec,
                        "sampleRate": sample_rate,
                        "outputSampleRate": output_sample_rate,
                        "bitDepth": bit_depth,
                        "channels": channels,
                        "bytes": bytes,
                    });
                    state.pending_misc_js.push(format!(
                        "(function(){{var f={};globalThis.__LUNAR_MEDIA_FORMAT__=f;var r=globalThis.__LUNAR_MEDIA_FORMAT_RESOLVERS__||[];globalThis.__LUNAR_MEDIA_FORMAT_RESOLVERS__=[];for(var i=0;i<r.length;i++)r[i](f)}})()",
                        format_json
                    ));
                }
            }
            PlayerEvent::Version(v) => {
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::version(v));
            }
            PlayerEvent::DeviceError(kind) => {
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::device_error(kind.as_str()));
            }
            PlayerEvent::MediaError {
                error,
                code,
                product_id,
                cause,
                ..
            } => {
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::media_error(
                        &error,
                        code.as_str(),
                        product_id.as_deref(),
                        cause.map(DeviceErrorKind::as_str),
                        owner,
                    ));
            }
            PlayerEvent::NetworkLost { seq, announced } => {
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::network_lost(owner, announced));
                // The SDK raises its network error on the first `idle` AFTER the loss reached it
                // (a cast's loss never does). Bridge-only: OS controls and Connect read
                // `PlayerEvent`s, and the `Stopped` that follows settles them.
                if announced && owner != crate::player::LoadOrigin::Connect {
                    state.pending_player_events.push(PlayerBridgeEvent::state(
                        PlaybackState::Idle.as_str(),
                        seq,
                        owner,
                    ));
                }
            }
            PlayerEvent::VolumeSync { level, muted } => {
                let level = state.player.note_session(level, muted);
                state
                    .pending_player_events
                    .push(PlayerBridgeEvent::volume(&level.report()));
            }
            PlayerEvent::ReplayRequest {
                track,
                expected_gen,
                position,
                play,
            } => {
                // Skipped when a newer load or stop minted since: re-arming would abort that load
                // or undo that stop. `rearm` decides it in the same exchange that mints.
                let player = state.player.clone();
                crate::state::rt_handle().spawn(async move {
                    match player.rearm(track, position, play, expected_gen) {
                        crate::player::Continuation::Started => {
                            crate::vprintln!("[REPLAY] re-armed retained source");
                        }
                        crate::player::Continuation::Superseded => {
                            crate::vprintln!(
                                "[REPLAY] re-arm skipped: superseded by a newer load/stop"
                            );
                        }
                    }
                });
            }
        }

        let batch = if should_flush {
            Some(take_flush_batch(state))
        } else {
            None
        };

        let should_schedule = if !should_flush && !state.flush_scheduled {
            state.flush_scheduled = true;
            true
        } else {
            false
        };

        // Take media_controls only if needed
        let mc = if matches!(mc_action, MediaControlAction::None) {
            None
        } else {
            state.media_controls.take()
        };

        PostLockEffects {
            batch,
            should_schedule,
            mc,
            mc_action,
            #[cfg(target_os = "windows")]
            thumbbar_playing,
        }
    });

    if let Some(effects) = effects {
        run_post_lock_effects(effects);
    }
}

/// Queue an event for the renderer from off the UI thread, behind every event already queued,
/// and have the UI thread flush it. The order is the one events are pushed in, under the
/// `AppState` lock: nothing pushed after this can reach the renderer ahead of it.
pub(crate) fn post_player_event(event: PlayerBridgeEvent) {
    let schedule = with_state(|state| {
        state.pending_player_events.push(event);
        !std::mem::replace(&mut state.flush_scheduled, true)
    });
    if schedule == Some(true) {
        schedule_flush_task();
    }
}

fn schedule_flush_task() {
    let mut task = FlushTask::new(0);
    post_delayed_task(ThreadId::UI, Some(&mut task), 24);
}

wrap_task! {
    struct FlushTask {
        _p: u8,
    }
    impl Task {
        fn execute(&self) {
            let batch = with_state(|state| {
                state.flush_scheduled = false;
                take_flush_batch(state)
            });
            if let Some(batch) = batch {
                run_flush_batch(batch);
            }
        }
    }
}

wrap_task! {
    pub(crate) struct PlayerEventTask {
        event: PlayerEvent,
        owner: crate::player::LoadOrigin,
    }
    impl Task {
        fn execute(&self) {
            handle_player_event(self.event.clone(), self.owner);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ui/flush.rs"]
mod tests;
