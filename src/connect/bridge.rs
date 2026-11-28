//! Player-to-receiver bridge state and event forwarding.
//!
//! When the TIDAL Connect receiver is active on this host, the events of
//! the loads it made (state changes, time updates, errors) are translated
//! to `BridgeEvent`s and forwarded to the receiver's playback task. When
//! inactive, the forwarding path short-circuits on an atomic flag: the hot
//! player loop pays no lock cost.
//!
//! The bridge owns its own statics here rather than being exposed as a
//! `Mutex<Option<Sender>>` in `ui/flush.rs`: that way `ui/` does not need
//! to know anything about `BridgeEvent`, and external code touches the
//! bridge only through `set_active` / `forward`.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use tokio::sync::mpsc;

use crate::connect::receiver::speaker_bridge::{BridgeEvent, EventStamp};
use crate::connect::types::PlayerState as ConnectPlayerState;
use crate::player::{LoadOrigin, PlaybackState, PlayerEvent};

/// `PlaybackController`'s generation, stored by its `set_media`, `stop` and `reset` for `forward`
/// to stamp on each event it sends. The receiver drops an event stamped with another generation;
/// an event of the previous load that `forward` sent after the generation moved carries the
/// new value, and only `EventStamp::seq` can still tell it from a new load's events.
pub(crate) static ENGINE_GEN: AtomicU64 = AtomicU64::new(0);

/// Fast check to skip the mutex lock when no receiver is active. Kept
/// separate from `BRIDGE_TX`; the common "receiver inactive" path only
/// reads an atomic.
static BRIDGE_ACTIVE: AtomicBool = AtomicBool::new(false);

/// Whether a Connect controller is currently connected. While false the
/// bridge is idle: local player events are not forwarded to the receiver at
/// all. The whole notify chain stays dormant until someone
/// connects. Toggled by the routing loop on the 0<->1 client edge.
static BRIDGE_HAS_CLIENT: AtomicBool = AtomicBool::new(false);

/// Sender for Connect bridge events. `Some` iff the receiver is active.
static BRIDGE_TX: Mutex<Option<mpsc::Sender<BridgeEvent>>> = Mutex::new(None);

/// Install or clear the bridge sender. Called by `ConnectManager` when it
/// starts or stops the receiver, and by `main` during app shutdown.
pub(crate) fn set_active(tx: Option<mpsc::Sender<BridgeEvent>>) {
    let active = tx.is_some();
    *BRIDGE_TX.lock().unwrap_or_else(|e| e.into_inner()) = tx;
    BRIDGE_ACTIVE.store(active, Ordering::Release);
    // BRIDGE_HAS_CLIENT is owned solely by the receiver routing loop, which resets
    // it on start and toggles it on client connect/disconnect. set_active must not
    // write it, or it could clobber a connect that races receiver startup. When
    // inactive, forward() short-circuits on BRIDGE_ACTIVE regardless.
}

/// Toggle whether a Connect controller is connected. While no client is
/// connected `forward` short-circuits, leaving the receiver fully idle so
/// local playback never drives its notify chain.
pub(crate) fn set_client_connected(connected: bool) {
    BRIDGE_HAS_CLIENT.store(connected, Ordering::Release);
}

/// Hand a load of the SDK's to the receiver's routing loop, the one owner of the controller's
/// queue. `false` when no loop can take it: none runs, it has shut down, or it is too far
/// behind. The caller then answers the load itself, since the loop never will.
///
/// Not gated on a connected client as `forward` is: a load reaches here only while a controller
/// owns the player, and the loop answers it even when the socket has gone.
pub(crate) fn route_load(load: crate::player::ipc::CastLoad) -> bool {
    let guard = BRIDGE_TX.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|tx| tx.try_send(BridgeEvent::LocalLoad(load)).is_ok())
}

/// Hand a `ModeToggle` to the receiver's routing loop. `false` when no loop can take it: none
/// runs, it has shut down, or it is too far behind.
pub(crate) fn route_mode_toggle(toggle: crate::connect::receiver::queue::ModeToggle) -> bool {
    let guard = BRIDGE_TX.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .is_some_and(|tx| tx.try_send(BridgeEvent::ModeToggle(toggle)).is_ok())
}

/// Forward a player event to the receiver, if active. Called from `ui::flush`'s per-event
/// hook on the player event loop, with `owner` the origin of the music the player thread
/// held when it emitted the event, not the origin of the latest load when it is handled.
///
/// Only a load the receiver made is the receiver's to hear. `ENGINE_GEN` cannot tell: the
/// receiver writes it and every event is stamped with it; a local track's end would match the
/// generation of a suspended session and step the queue it keeps into the player.
pub(crate) fn forward(event: &PlayerEvent, owner: LoadOrigin) {
    if owner != LoadOrigin::Connect {
        return;
    }
    // Idle unless the receiver is running AND a controller is connected: with
    // nobody to notify, forwarding/notify is wasted work. Resumes
    // the instant a client connects.
    if !BRIDGE_ACTIVE.load(Ordering::Acquire) || !BRIDGE_HAS_CLIENT.load(Ordering::Acquire) {
        return;
    }
    if matches!(event, PlayerEvent::TimeUpdate(..)) {
        // Log once to confirm the bridge forwarding path is live.
        static LOGGED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
        if !LOGGED.swap(true, Ordering::Relaxed) {
            crate::vprintln!("[connect::bridge] First TimeUpdate forwarded to receiver");
        }
    }
    let guard = match BRIDGE_TX.lock() {
        Ok(g) => g,
        Err(_) => return,
    };
    let tx = match guard.as_ref() {
        Some(tx) => tx,
        None => return,
    };

    let engine_gen = ENGINE_GEN.load(Ordering::Relaxed);
    let from = |seq: u32| EventStamp { engine_gen, seq };

    let bridge_event = match event {
        PlayerEvent::StateChange(state, seq) => match state {
            PlaybackState::Ready => Some(BridgeEvent::Prepared { from: from(*seq) }),
            PlaybackState::Active => Some(BridgeEvent::StatusUpdated {
                state: ConnectPlayerState::Playing,
                from: from(*seq),
            }),
            PlaybackState::Paused => Some(BridgeEvent::StatusUpdated {
                state: ConnectPlayerState::Paused,
                from: from(*seq),
            }),
            PlaybackState::Idle => Some(BridgeEvent::StatusUpdated {
                state: ConnectPlayerState::Buffering,
                from: from(*seq),
            }),
            PlaybackState::Completed => Some(BridgeEvent::PlaybackCompleted {
                has_next_media: false,
                from: from(*seq),
            }),
            PlaybackState::Stopped => Some(BridgeEvent::StatusUpdated {
                state: ConnectPlayerState::Idle,
                from: from(*seq),
            }),
            // Connect's state set has no seeking, and the seek's own answer reaches the
            // controller as the `TimeUpdate` that follows it.
            PlaybackState::Seeking => None,
        },
        // A promotion only ever moves this host's own queue: a fade arms on the renderer's staged
        // next, and only while the current load is local (`preload::next_is_current`). The
        // controller's queue never moves; adopting the step would pull the receiver's index off
        // the track the cast plays.
        PlayerEvent::CrossfadePromoted(..) => None,
        PlayerEvent::TimeUpdate(seconds, seq) | PlayerEvent::StartPosition(seconds, seq) => {
            let ms = (*seconds * 1000.0) as u64;
            Some(BridgeEvent::ProgressUpdated {
                progress_ms: ms,
                duration_ms: 0,
                from: from(*seq),
            })
        }
        PlayerEvent::MediaError { error, seq, .. } => Some(BridgeEvent::PlaybackError {
            status_code: error.clone(),
            from: from(*seq),
        }),
        // Zero is the sentinel a failed load emits to settle the SDK's `mediaduration` await,
        // not a length: forwarding it would announce a track of no duration to the controller.
        PlayerEvent::Duration(secs, seq, track_id) if *secs > 0.0 => {
            Some(BridgeEvent::DurationMeasured {
                duration_ms: (*secs * 1000.0) as u64,
                track_id: track_id.clone(),
                from: from(*seq),
            })
        }
        // A dead network stops the local player for good; the controller has to hear it
        // or it goes on rendering a track that will never advance. Routed through the error
        // arm rather than a `StatusUpdated`, because the receiver answers this one by
        // settling to `Stopped` FIRST: a status alone leaves `PbState::Started` standing,
        // and the status recomputed from it re-asserts `Playing` to the phone.
        PlayerEvent::NetworkLost { seq, .. } => Some(BridgeEvent::PlaybackError {
            status_code: "network connection lost".to_string(),
            from: from(*seq),
        }),
        // The guard above owns the real measurement; this is its zero sentinel.
        PlayerEvent::Duration(..) => None,
        // Local surfaces the controller does not render: it neither picks this speaker's
        // output device nor shows its codec badge, and volume sync is this host's own
        // digital gain.
        PlayerEvent::AudioDevices(..)
        | PlayerEvent::MediaFormat { .. }
        | PlayerEvent::Version(..)
        | PlayerEvent::VolumeSync { .. } => None,
        // An internal re-arm instruction, not a transport transition: whatever it re-arms
        // to announces itself with its own `StateChange`.
        PlayerEvent::ReplayRequest { .. } => None,
        // The recoverable kinds re-arm playback and announce themselves through the
        // `StateChange` that follows. `FormatNotSupported` does not, and whether the
        // controller should hear that one is a question this arm does not answer.
        PlayerEvent::DeviceError(..) => None,
    };

    if let Some(evt) = bridge_event {
        let _ = tx.try_send(evt);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/connect/bridge.rs"]
pub(crate) mod tests;
