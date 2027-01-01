use crate::app_state::{IpcMessage, with_state};
use crate::ipc::plugin::handle_jsrt_fire_and_forget;
use crate::ipc::window::handle_window_ipc;
use crate::player::ipc::{CastGate, CastLoad, PlayerIpc, parse_player_ipc};
use crate::ui::flush::{FlushBatch, run_flush_batch, take_flush_batch};

/// Channels whose args may carry secrets - logged by name only. Default-redacts every
/// privileged channel (so a new one can't leak by omission) plus signed media-load URLs.
fn should_redact_args(channel: &str) -> bool {
    crate::ui::is_privileged_channel(channel)
        || matches!(
            channel,
            "player.load" | "player.load_dash" | "player.recover" | "player.preload"
        )
}

/// A request as the log may show it: the args only on a channel that cannot carry a secret.
pub(crate) struct LoggableRequest<'a>(pub(crate) &'a IpcMessage);

impl std::fmt::Display for LoggableRequest<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let msg = self.0;
        // Truncation isn't redaction: a redacted channel shows its name only.
        if should_redact_args(&msg.channel) {
            write!(
                f,
                "IpcMessage {{ channel: {:?}, args: [<redacted>] }}",
                crate::ui::log_safe_channel(&msg.channel)
            )
        } else {
            write!(f, "{msg}")
        }
    }
}

/// Parses a renderer request, logging the failure once. `None` when it does not parse.
pub(crate) fn parse_ipc_request(request: &str) -> Option<IpcMessage> {
    match IpcMessage::parse(request) {
        Ok(msg) => Some(msg),
        Err(e) => {
            // The failure, never the envelope: it is renderer-supplied and may carry a capability,
            // which must not reach the log. Serde names the offending field and position without
            // echoing a well-formed one (`cap` only appears in the message when it is not a string,
            // which no issued capability is).
            crate::vprintln!("Received an IPC message that does not parse: {e}");
            None
        }
    }
}

pub(crate) fn handle_ipc_message(msg: &IpcMessage) {
    if msg.channel == "player.dbg" {
        // Diagnostic-only; JS gates emission on the log level before it reaches here.
        crate::vprintln2!("[JS-DBG] {:?}", msg.args);
        return;
    }

    if msg.channel == "player.network_failed" {
        crate::audio::outage::suspect_for_page();
        return;
    }
    // Every new page says this once its store is up: it missed a notice told before it.
    if msg.channel == "player.normalization" {
        crate::audio::outage::tell_again();
    }

    // Args may carry secrets (tokens, signed URLs, AES keys): they must never hit the
    // persistent sink.
    crate::vprintln!("IPC Message: {}", LoggableRequest(msg));

    if msg.channel.starts_with("player.") {
        handle_player_ipc(msg);
    } else if msg.channel.starts_with("connect.") {
        crate::connect::ipc::handle_connect_ipc(msg);
    } else if msg.channel.starts_with("jsrt.") {
        handle_jsrt_fire_and_forget(msg);
    } else {
        handle_window_ipc(msg);
    }
}

#[derive(Default)]
struct PlayerIpcEffects {
    batch: Option<FlushBatch>,
    mc: Option<crate::platform::media_controls::OsMediaControls>,
    mc_metadata: Option<(crate::state::TrackMetadata, Option<f64>)>,
    clip_state: Option<crate::player::PlaybackState>,
}

/// Whether a measured length may be published under an announced track's name. Two ids match
/// or nothing does: an unidentified payload is not evidence of sameness.
pub(crate) fn same_track(measured: Option<&str>, announced: Option<&str>) -> bool {
    matches!((measured, announced), (Some(a), Some(b)) if a == b)
}

/// A load the gate refused, answered to the renderer alone. Through `handle_player_event` it
/// would also reach the Connect receiver, which would read it as its own track failing.
fn refuse_takeover(
    state: &mut crate::app_state::AppState,
    channel: &str,
    load_id: Option<u64>,
) -> PlayerIpcEffects {
    crate::vprintln!("[IPC]    {channel} refused: a TIDAL Connect controller owns the player");
    state
        .pending_player_events
        .push(crate::bridge::PlayerBridgeEvent::cast_owns_player(load_id));
    PlayerIpcEffects {
        batch: Some(take_flush_batch(state)),
        ..Default::default()
    }
}

/// A load of the SDK's during a cast, handed to the receiver's routing loop, the one owner of
/// the controller's queue. The loop answers it once it has looked the track up in that queue;
/// refused here when no loop can take it.
fn route_to_cast(
    state: &mut crate::app_state::AppState,
    channel: &str,
    load: CastLoad,
) -> PlayerIpcEffects {
    let load_id = load.load_id;
    if crate::connect::bridge::route_load(load) {
        crate::vprintln!("[IPC]    {channel} handed to the TIDAL Connect receiver");
        PlayerIpcEffects::default()
    } else {
        refuse_takeover(state, channel, Some(load_id))
    }
}

fn handle_player_ipc(msg: &IpcMessage) {
    let effects = with_state(|state| {
        // Read under the `AppState` lock, which the receiver also holds for every load and stop
        // it issues: no cast can begin between this read and the command it lets through.
        let owner = crate::player::current_load().1;
        match parse_player_ipc(&msg.channel, &msg.args)
            .map(|player_ipc| (player_ipc.cast_gate(owner), player_ipc))
        {
            Ok((CastGate::Route(load), _)) => route_to_cast(state, &msg.channel, load),
            Ok((CastGate::Refuse, player_ipc)) => {
                refuse_takeover(state, &msg.channel, player_ipc.load_id())
            }
            Ok((CastGate::Drop, _)) => {
                crate::vprintln!(
                    "[IPC]    {} dropped: a TIDAL Connect controller owns the player",
                    msg.channel
                );
                PlayerIpcEffects::default()
            }
            Ok((CastGate::Pass, player_ipc)) => match player_ipc {
                PlayerIpc::Load {
                    source,
                    product_id,
                    intent,
                    gains,
                    load_id,
                    ..
                } => {
                    let opening = crate::player::ResumePolicy::for_page_load(load_id);
                    state
                        .player
                        .load(source.into_track(product_id, gains), intent, opening);
                    PlayerIpcEffects::default()
                }
                PlayerIpc::LoadDash {
                    init_url,
                    segment_urls,
                    format,
                    product_id,
                    gains,
                    want_play,
                } => {
                    state.player.load_dash(
                        init_url,
                        segment_urls,
                        format,
                        product_id,
                        gains,
                        crate::player::LoadStart::page(want_play),
                    );
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Recover {
                    source,
                    target_time,
                } => {
                    state.player.recover(source, target_time);
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Preload {
                    source,
                    product_id,
                    gains,
                } => {
                    // The renderer names the track by the SDK's playbackinfo answer the
                    // stream came from; the SDK's own delegate carries only the url triple.
                    // An absent tag publishes nothing, but a tag naming ANOTHER track does
                    // not fail closed: `same_track` compares ids; that track's own
                    // announcement is given this one's length.
                    let track = source.into_track(product_id, gains);
                    let governor = state.player.governor().clone();
                    // Claimed here, in arrival order: spawned, a cancel the page sent first
                    // could land after it and retire it. Only the fetch is spawned.
                    crate::audio::preload::start_preload(
                        crate::state::rt_handle(),
                        track,
                        governor,
                    );
                    PlayerIpcEffects::default()
                }
                PlayerIpc::PreloadCancel => {
                    crate::audio::preload::cancel_preload();
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Normalization { mode } => {
                    state.player.set_normalization(mode);
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Metadata { payload } => {
                    let meta = crate::util::metadata::parse_track_metadata(&payload);
                    let announced = meta.clone();
                    let mc = state.media_controls.take();
                    // The measurement's own tag vouches for the length; the shared
                    // metadata slot cannot, being rewritten by a track's first frame.
                    // Nothing is cleared here either: a measurement can land before its
                    // own metadata, and no `Duration` event is owed to replace it.
                    let length = state
                        .media_duration
                        .as_ref()
                        .filter(|d| same_track(d.track_id.as_deref(), meta.id.as_deref()))
                        .map(|d| d.secs);
                    *crate::state::CURRENT_METADATA
                        .lock()
                        .unwrap_or_else(|e| e.into_inner()) = Some(meta);
                    let mc_metadata = Some((announced, length));
                    PlayerIpcEffects {
                        mc,
                        mc_metadata,
                        ..Default::default()
                    }
                }
                // A refused command is logged by the player itself: `sendIpc` has no reply.
                PlayerIpc::Play => {
                    let _ = state.player.play();
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Pause | PlayerIpc::PauseOwn => {
                    let _ = state.player.pause();
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Stop => {
                    let _ = state.player.stop(crate::player::StopScope::As(
                        crate::player::LoadOrigin::Local,
                    ));
                    PlayerIpcEffects::default()
                }
                PlayerIpc::Release => {
                    let _ = state.player.release();
                    PlayerIpcEffects::default()
                }
                PlayerIpc::ClipState(st) => PlayerIpcEffects {
                    mc: state.media_controls.take(),
                    clip_state: Some(st),
                    ..Default::default()
                },
                PlayerIpc::Seek { time } => {
                    let seq = crate::player::current_gen();
                    state.pending_time_update = Some((time, seq));
                    let batch = take_flush_batch(state);
                    let _ = state.player.seek(time);
                    PlayerIpcEffects {
                        batch: Some(batch),
                        ..Default::default()
                    }
                }
                PlayerIpc::Volume { volume, seen } => {
                    let _ = state.player.set_volume(volume, seen);
                    PlayerIpcEffects::default()
                }
                PlayerIpc::DevicesGet => {
                    let _ = state.player.get_audio_devices();
                    PlayerIpcEffects::default()
                }
                PlayerIpc::DevicesSet { id, mode } => {
                    let _ = state.player.set_audio_device(id, mode);
                    PlayerIpcEffects::default()
                }
            },
            Err(e) => {
                crate::vprintln!("[IPC]    Invalid player IPC ({}): {:?}", msg.channel, e);
                PlayerIpcEffects::default()
            }
        }
    });

    if let Some(mut effects) = effects {
        if let (Some(mc), Some((meta, duration))) = (&mut effects.mc, &effects.mc_metadata) {
            mc.set_metadata(
                &meta.title,
                &meta.artist,
                &meta.album,
                meta.cover_url.as_deref(),
                *duration,
            );
        }

        if let (Some(mc), Some(st)) = (&mut effects.mc, effects.clip_state) {
            mc.set_playback(st);
        }

        // The taskbar shows the clip too, playing only while `Active`: a clip has no `Seeking`
        // or `Idle`.
        #[cfg(target_os = "windows")]
        if let Some(st) = effects.clip_state {
            crate::platform::thumbbar::set_playing(st == crate::player::PlaybackState::Active);
        }

        if effects.mc.is_some() {
            with_state(|state| {
                state.media_controls = effects.mc.take();
            });
        }

        if let Some(batch) = effects.batch {
            run_flush_batch(batch);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/ipc/player.rs"]
mod tests;
