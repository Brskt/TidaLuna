//! The routing task: one turn for each event of a phone, of this host's player or of its page.

use std::net::IpAddr;

use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use super::cast::CastBoard;
use super::client_comm::{ClientCommunicator, DispatchedCommand, classify_command};
use super::outbox::Outbox;
use super::playback::PlaybackController;
use super::queue::{CastRoute, QueueManager, QueueStep};
use super::session::ReceiverSession;
use super::settle::settle;
use super::speaker_bridge::BridgeEvent;
use super::{Inlets, dump};
use crate::bridge::PlayerBridgeEvent;
use crate::connect::bridge::{BridgeRx, Tick};
use crate::connect::types::{RequestResult, position_ms};
use crate::connect::ws::server::ClientEvent;

pub(super) async fn routing_loop(
    mut client_comm: ClientCommunicator,
    mut session_mgr: ReceiverSession,
    mut playback_ctrl: PlaybackController,
    mut queue_mgr: QueueManager,
    mut board: CastBoard,
    outbox: Outbox,
    inlets: Inlets,
    cancel: CancellationToken,
) {
    crate::vprintln!("[connect::receiver] Routing loop started");

    // Open WS client sockets. The empty<->non-empty edge toggles the bridge idle
    // state (bridge::set_client_connected): while empty, local player events are
    // not forwarded to the receiver at all; the connect notify chain
    // stays dormant. A socket's connect is taken before its messages and its
    // disconnect (one channel, see `ClientEvent`). The set holds exactly the
    // sockets whose disconnect is still to come. The server keeps listening and
    // stays discoverable regardless. Reset the flag here: a
    // stale value from a previous receiver session can't leak in.
    let mut connected_sockets: std::collections::HashSet<u32> = std::collections::HashSet::new();
    crate::connect::bridge::set_client_connected(false);
    let Inlets {
        bridge: BridgeRx {
            events: mut bridge_rx,
            mut progress,
        },
        clients: mut client_rx,
    } = inlets;

    // The token is raced against each turn as a whole, the arm's work included, not read only
    // between turns: an arm awaits the network (queue HTTP, up to HTTP_TIMEOUT_SECS). A turn the
    // token cannot interrupt outlives the receiver's deadline, and the abort that follows skips
    // the teardown below.
    loop {
        let turn = cancel.run_until_cancelled(async {
        tokio::select! {
            // WS client sockets (connect, messages, disconnect), each socket's in the order
            // it lived them. No message is taken before its socket's connect or after its
            // disconnect; none arms the bridge or a session for a socket that is gone.
            Some(event) = client_rx.recv() => {
                match event {
                    ClientEvent::Connected(socket_id) => {
                        connected_sockets.insert(socket_id);
                        crate::connect::bridge::set_client_connected(true);
                        crate::vprintln!("[connect::receiver] Client {} connected", socket_id);
                    }
                    ClientEvent::Message { socket_id: sid, message, held } => {
                        let command = message.get("command")
                            .and_then(|v| v.as_str()).unwrap_or("").to_string();
                        let request_id = message.get("requestId").and_then(|v| v.as_u64());
                        crate::vprintln!("[connect::receiver] <- {} (socket {}, rid={:?})", command, sid, request_id);
                        crate::vprintln3!("[connect::receiver] <- {}", dump::Dump(&message));
                        let admission = session_mgr.admission(sid);
                        let result = match classify_command(sid, &command, message, admission) {
                            DispatchedCommand::Dropped { command } => {
                                crate::vprintln!("[connect::receiver] Dropped {} from socket {} ({:?})", command, sid, admission);
                                None
                            }
                            DispatchedCommand::Session { socket_id, command, payload } => {
                                session_mgr.handle_command(socket_id, &command, &payload);
                                None // Sessions have their own notification protocol
                            }
                            DispatchedCommand::Playback { command, payload } => {
                                dispatch_playback(&mut playback_ctrl, &mut queue_mgr, &command, &payload);
                                Some(RequestResult::Done)
                            }
                            DispatchedCommand::Queue { socket_id, command, payload } => {
                                queue_mgr.handle_command(socket_id, request_id, &command, &payload).await
                            }
                        };
                        // The message's tree is gone with its command: its share of the inbound
                        // budget goes back.
                        drop(held);
                        // Sent ahead of the effects this command queued, which `settle` writes:
                        // the order the phones take.
                        if let Some(result) = result
                            && let Some(rid) = request_id
                            && let Ok(reply) = serde_json::to_value(result.answer(rid))
                        {
                            let _ = client_comm.send_to(sid, &reply).await;
                        }
                    }
                    ClientEvent::Disconnected(socket_id) => {
                        connected_sockets.remove(&socket_id);
                        crate::connect::bridge::set_client_connected(!connected_sockets.is_empty());
                        session_mgr.handle_disconnect(socket_id);
                    }
                }
            }

            // The latest progress tick. The bridge empties the slot before it queues any other
            // event; a tick is never heard after an event the player emitted later.
            Ok(()) = progress.changed() => {
                let tick = *progress.borrow_and_update();
                if let Some(Tick { progress_ms, from }) = tick {
                    playback_ctrl.on_progress_updated(progress_ms, 0, from);
                }
            }

            Some(found) = board.next_found() => board.name(found),

            // Bridge events: the local player's, and the loads the SDK asks for during a cast
            Some(event) = bridge_rx.recv() => {
                match event {
                    BridgeEvent::Prepared { from } => {
                        crate::vprintln!("[connect::bridge] <- Prepared ({:?})", from);
                        playback_ctrl.on_prepared(from);
                    }
                    BridgeEvent::StatusUpdated { ref state, from } => {
                        crate::vprintln!("[connect::bridge] <- StatusUpdated {:?} ({:?})", state, from);
                        playback_ctrl.on_status_updated(*state, from);
                    }
                    // A load's start position; its ticks come through the slot above.
                    BridgeEvent::ProgressUpdated { progress_ms, duration_ms, from } => {
                        playback_ctrl.on_progress_updated(progress_ms, duration_ms, from);
                    }
                    BridgeEvent::PlaybackCompleted { from } => {
                        crate::vprintln!("[connect::bridge] <- PlaybackCompleted ({:?})", from);
                        playback_ctrl.on_playback_completed(from);
                    }
                    BridgeEvent::PlaybackError { ref status_code, from } => {
                        crate::vprintln!("[connect::bridge] <- PlaybackError {} ({:?})", status_code, from);
                        playback_ctrl.on_playback_error(status_code, from);
                    }
                    BridgeEvent::DurationMeasured { duration_ms, ref track_id, from } => {
                        crate::vprintln!("[connect::bridge] <- DurationMeasured {}ms ({:?})", duration_ms, from);
                        playback_ctrl.on_duration_measured(duration_ms, track_id.as_deref(), from);
                    }
                    BridgeEvent::ModeToggle(toggle) => {
                        crate::vprintln!("[connect::bridge] <- ModeToggle {:?}", toggle);
                        queue_mgr.toggle_mode(toggle).await;
                    }
                    BridgeEvent::EndCast { id } => {
                        let shown = board.shows(id);
                        crate::vprintln!("[connect::bridge] <- EndCast {} (shown: {})", id, shown);
                        if shown {
                            session_mgr.end_from_host();
                        }
                    }
                    BridgeEvent::PlayAbandoned { load_gen } => {
                        crate::vprintln!("[connect::bridge] <- PlayAbandoned (load {})", load_gen);
                        if playback_ctrl.is_stopped() && load_gen == crate::player::current_load().0 {
                            queue_mgr.replay(playback_ctrl.position_ms()).await;
                        }
                    }
                    BridgeEvent::LocalLoad(load) => {
                        // Answered before anything is selected or stepped. The receiver's load of
                        // the new track mints once the turn settles; the answer reaches the
                        // renderer ahead of every event that load sends.
                        let route = queue_mgr.cast_route(&load.product_id, load.act, crate::player::current_load().1);
                        crate::ui::flush::post_player_event(route.answer(load.load_id, playback_ctrl.position_ms()));
                        match route {
                            CastRoute::Select { index } => {
                                crate::vprintln!("[connect::receiver] Local pick {} plays from the queue (index {})", load.product_id, index);
                                queue_mgr.select_pick(index).await;
                            }
                            CastRoute::Playing => {
                                crate::vprintln!("[connect::receiver] Local load {} is the track the cast plays", load.product_id);
                            }
                            // The answer keeps the SDK's play of the reloaded entry off the cast, and
                            // it is the page's whole reply: a step refused with no queue loaded has
                            // no one left to tell, beyond the log `step` writes.
                            CastRoute::Next => {
                                crate::vprintln!("[connect::receiver] Local next");
                                let _ = queue_mgr.step(QueueStep::Next).await;
                            }
                            CastRoute::Previous => {
                                crate::vprintln!("[connect::receiver] Local previous");
                                let _ = queue_mgr.step(QueueStep::Previous).await;
                            }
                            CastRoute::RefusePick => {
                                crate::vprintln!("[connect::receiver] Local pick {} is not the cast's to take", load.product_id);
                                // Read from what plays, not from the window: none may be loaded.
                                if let Some(media) = playback_ctrl.current_media() {
                                    crate::connect::ipc::post_emit_with_data("connect.receiver.media_changed", &media.page_payload());
                                }
                            }
                            CastRoute::Refuse => {
                                crate::vprintln!("[connect::receiver] Local load {} refused (act: {:?})", load.product_id, load.act);
                            }
                        }
                    }
                }
            }

            else => return false,
        }
        settle(&outbox, &client_comm, &session_mgr, &mut playback_ctrl, &mut queue_mgr, &board).await;
        show_cast(&mut board, &session_mgr, &client_comm).await;
        true
        })
        .await;
        if turn != Some(true) {
            break;
        }
    }

    for load_id in unserved_loads(&mut bridge_rx) {
        crate::ui::flush::post_player_event(PlayerBridgeEvent::cast_owns_player(Some(load_id)));
    }

    // The phone hears the session end before its socket closes, as TIDAL's own receiver says it
    // (`notifyEndedAndClose`). Queued here, written by `shutdown`, which flushes before closing.
    if let Some(revoked) = session_mgr.revoke() {
        for socket_id in revoked.sockets {
            let _ = client_comm.send_to(socket_id, &revoked.notice).await;
        }
    }

    // A receiver switched off mid-cast gets no `SessionEnded`: the loop is cancelled before any
    // disconnect is read, and the controller would own the player for the rest of the process.
    // `reset` stops only a cast (`StopScope::Cast`), leaving local music alone.
    playback_ctrl.reset();
    crate::connect::ipc::post_emit("connect.receiver.modes_released");
    drop(board);

    client_comm.shutdown().await;
    crate::vprintln!("[connect::receiver] Routing loop ended");
}

/// Shows the live session's cast, or none, when the turn changed it.
async fn show_cast(
    board: &mut CastBoard,
    session_mgr: &ReceiverSession,
    client_comm: &ClientCommunicator,
) {
    let session = session_mgr.live();
    if board.follows(session) {
        return;
    }
    let peer = match session_mgr.members().first() {
        Some(&socket_id) => client_comm.peer_of(socket_id).await,
        None => None,
    };
    // The server listens on IPv4 alone.
    let ip = peer.and_then(|peer| match peer {
        IpAddr::V4(ip) => Some(ip),
        IpAddr::V6(_) => None,
    });
    board.show(session, ip);
}

/// The loads taken into the channel that the loop ended before serving, each owed an answer: the
/// SDK waits on a load with no timeout. Closing first makes a later one fail at its sender
/// instead of landing behind the drain.
fn unserved_loads(bridge_rx: &mut mpsc::Receiver<BridgeEvent>) -> Vec<u64> {
    bridge_rx.close();
    std::iter::from_fn(|| bridge_rx.try_recv().ok())
        .filter_map(|event| match event {
            BridgeEvent::LocalLoad(load) => Some(load.load_id),
            _ => None,
        })
        .collect()
}

/// Dispatch a playback command from a mobile client to the PlaybackController, and to the track
/// waiting on a token: the controller holds no media for that one, and its replay opens as the
/// last command left it.
pub(super) fn dispatch_playback(
    ctrl: &mut PlaybackController,
    queue: &mut QueueManager,
    command: &str,
    payload: &serde_json::Value,
) {
    match command {
        "play" => {
            ctrl.play();
            queue.play_pending_media(true);
        }
        "pause" => {
            ctrl.pause();
            queue.play_pending_media(false);
        }
        "stop" => {
            // A late `updateServerInfo` would otherwise play the waiting track.
            queue.cancel_pending_media();
            ctrl.stop();
        }
        "seek" => {
            crate::vprintln!("[connect::playback] seek payload: {}", payload);
            let Some(pos) = payload.get("position").and_then(position_ms) else {
                crate::verr!("[connect::playback] seek refused: no position in milliseconds");
                return;
            };
            crate::vprintln!("[connect::playback] seek to {}ms", pos);
            ctrl.seek(pos);
            queue.seek_pending_media(pos);
        }
        _ => {}
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/receiver/routing.rs"]
mod tests;
