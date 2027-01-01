//! Applying what the services asked for during a turn of the routing loop.

use std::collections::VecDeque;

use super::cast::CastBoard;
use super::client_comm::ClientCommunicator;
use super::metadata::emit_receiver_metadata;
use super::outbox::{Effect, Outbox};
use super::playback::{PlaybackController, PlaybackInternalEvent, PlaybackNotifyEvent};
use super::queue::{QueueManager, QueueNotifyEvent};
use super::session::{ReceiverSession, SessionEnd, SessionInternalEvent, SessionNotifyEvent};

/// The services' effects of a turn, applied before it ends: a phone hears its session start before
/// the answer to what it sends next, and a word for the session's phones reaches that session. Each
/// is applied whole, what it asks for in turn (a load announcing its media) before the next.
pub(super) async fn settle(
    outbox: &Outbox,
    client_comm: &ClientCommunicator,
    session_mgr: &ReceiverSession,
    playback_ctrl: &mut PlaybackController,
    queue_mgr: &mut QueueManager,
    board: &CastBoard,
) {
    let mut waiting = VecDeque::new();
    loop {
        let mut asked = outbox.take();
        asked.append(&mut waiting);
        waiting = asked;
        let Some(effect) = waiting.pop_front() else {
            break;
        };
        match effect {
            Effect::Session(SessionNotifyEvent::Unicast { socket_id, message }) => {
                let _ = client_comm.send_to(socket_id, &message).await;
            }
            Effect::Session(SessionNotifyEvent::Close { socket_id }) => {
                client_comm.close_after_drain(socket_id).await;
            }
            Effect::Session(SessionNotifyEvent::Internal(SessionInternalEvent::SessionEnded(
                end,
            ))) => {
                playback_ctrl.reset();
                // A suspended session keeps its queue, never a track waiting on its token.
                queue_mgr.cancel_pending_media();
                // The page restores its own shuffle and repeat as it takes the player back.
                crate::connect::ipc::post_emit("connect.receiver.modes_released");
                match end {
                    // Kept for a `resumeSession`: its phone steps on through the same queue.
                    SessionEnd::Suspended => {}
                    SessionEnd::Over => queue_mgr.end_session(),
                }
            }
            Effect::Session(SessionNotifyEvent::Internal(
                SessionInternalEvent::SessionStarted { session_id },
            )) => {
                crate::vprintln!("[connect::receiver] Session started: {}", session_id);
                // A resumed session keeps its queue: the page shows its modes again.
                queue_mgr.announce_modes();
            }
            Effect::Playback(PlaybackNotifyEvent::ToSession(msg)) => {
                client_comm.send_to_each(&session_mgr.members(), &msg).await;
            }
            Effect::Playback(PlaybackNotifyEvent::Internal(
                PlaybackInternalEvent::MediaCompleted,
            )) => queue_mgr.on_media_ended().await,
            Effect::Queue(event) => {
                apply_queue_effect(
                    *event,
                    client_comm,
                    session_mgr,
                    playback_ctrl,
                    queue_mgr,
                    board,
                )
                .await
            }
        }
    }
}

/// What the queue asks of the routing loop: a word for the session's phones or for this host's
/// page, work for playback, or its own work once the words queued ahead of it are out.
async fn apply_queue_effect(
    event: QueueNotifyEvent,
    client_comm: &ClientCommunicator,
    session_mgr: &ReceiverSession,
    playback_ctrl: &mut PlaybackController,
    queue_mgr: &mut QueueManager,
    board: &CastBoard,
) {
    match event {
        QueueNotifyEvent::DeviceKnown { device } => board.identify(device),
        QueueNotifyEvent::ToSession(msg) => {
            client_comm.send_to_each(&session_mgr.members(), &msg).await;
        }
        QueueNotifyEvent::ToSocket { socket_id, message } => {
            let _ = client_comm.send_to(socket_id, &message).await;
        }
        QueueNotifyEvent::SetMedia {
            media_info,
            source,
            media_seq_no,
            opening,
        } => {
            crate::vprintln!(
                "[connect::receiver] SetMedia: {} (seq={}, {:?})",
                media_info.item_id,
                media_seq_no,
                opening
            );
            playback_ctrl.set_media(media_info.clone(), source, media_seq_no, opening);
            emit_receiver_metadata(&media_info);
        }
        QueueNotifyEvent::SetVolume { level } => {
            // The mirror gets the report of what the player applied: its count is what lets
            // the page's later levels be told apart from stale ones.
            if let Some(level) = playback_ctrl.set_volume(level) {
                crate::connect::ipc::post_emit_with_data(
                    "connect.receiver.volume_changed",
                    &level.report(),
                );
            }
        }
        QueueNotifyEvent::SetMute { mute } => {
            // The mirror gets the levels the player settled on, not the command: an unmute
            // restores a level only the player knows, and TIDAL's store would otherwise pick
            // its own.
            if let Some(level) = playback_ctrl.set_mute(mute) {
                crate::connect::ipc::post_emit_with_data(
                    "connect.receiver.mute_changed",
                    &level.report(),
                );
            }
        }
        QueueNotifyEvent::ModesChanged {
            repeat_mode,
            shuffled,
        } => {
            crate::connect::ipc::post_emit_with_data(
                "connect.receiver.modes_changed",
                &serde_json::json!({ "repeatMode": repeat_mode, "shuffled": shuffled }),
            );
        }
        QueueNotifyEvent::ReloadAfterChange {
            socket_id,
            request_id,
        } => {
            queue_mgr.reload_after_change(socket_id, request_id).await;
        }
    }
}
