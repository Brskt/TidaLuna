pub(crate) mod bridge;
pub(crate) mod consts;
pub(crate) mod controller;
pub(crate) mod failure_latch;
pub(crate) mod ipc;
pub(crate) mod mdns;
pub(crate) mod receiver;
pub(crate) mod runtime;
#[cfg(test)]
pub(crate) mod testing;
pub(crate) mod token_state;
pub(crate) mod types;
pub(crate) mod ws;

use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;

use bridge::BridgeTx;
use controller::TidalConnectController;
use mdns::browser::{BrowserEvent, MdnsBrowser};
use receiver::ConnectReceiver;
use runtime::TaskGroup;
use types::ReceiverConfig;

/// Graceful budget for tearing Connect down on process exit: just enough to
/// unregister mDNS and send WS close frames before aborting (the OS reclaims the rest).
pub(crate) const EXIT_SHUTDOWN_BUDGET: Duration = Duration::from_millis(250);

pub(crate) struct ConnectManager {
    controller: Option<Arc<Mutex<TidalConnectController>>>,
    /// What TIDAL sent before the controller existed (the first discovery builds it).
    session_credential: Option<String>,
    /// The quality TIDAL last set, kept whether or not a controller or a session exists to hand
    /// it to.
    session_quality: Option<String>,
    receiver: Option<ConnectReceiver>,
    bridge_tx: Option<BridgeTx>,
    controller_tasks: Arc<TaskGroup>,
}

impl ConnectManager {
    pub(crate) fn new() -> Self {
        Self {
            controller: None,
            session_credential: None,
            session_quality: None,
            receiver: None,
            bridge_tx: None,
            controller_tasks: Arc::new(TaskGroup::new()),
        }
    }

    /// Initialize the controller (mDNS browser) and spawn the browser event loop.
    pub(crate) fn init_controller(&mut self) -> anyhow::Result<()> {
        if self.controller.is_some() {
            return Ok(());
        }

        let (event_tx, event_rx) = mpsc::channel::<BrowserEvent>(64);
        let browser = MdnsBrowser::new(event_tx)?;
        let controller = self.install_controller(TidalConnectController::new(Some(browser)));

        // Spawn browser event polling task on the tokio runtime
        // (init_controller may be called from the CEF UI thread, not a tokio context).
        // The TaskGroup requires a tokio context at spawn time: enter the
        // runtime before invoking it.
        let ctrl = controller.clone();
        let Some(rt) = crate::state::RT_HANDLE.get() else {
            anyhow::bail!("Tokio runtime not available");
        };
        let _guard = rt.enter();
        // Ends on the group's token. The controller holds the sender and this task holds the
        // controller, which keeps the channel from ever closing.
        let cancel = self.controller_tasks.cancel_token();
        self.controller_tasks.spawn(
            "controller-browser-loop",
            relay_browser_events(ctrl, event_rx, cancel),
        )?;

        crate::vprintln!("[connect] Controller initialized");
        Ok(())
    }

    /// Adopt a new controller, handing it what TIDAL sent before it existed.
    fn install_controller(
        &mut self,
        mut controller: TidalConnectController,
    ) -> Arc<Mutex<TidalConnectController>> {
        controller.set_session_credential(self.session_credential.as_deref());
        let controller = Arc::new(Mutex::new(controller));
        self.controller = Some(controller.clone());
        controller
    }

    /// Store the account id TIDAL names, and update the live controller if there is one.
    /// The token and the server URLs are not taken from the renderer: see `controller::server_info`.
    pub(crate) fn set_session_credential(&mut self, credential: &str) {
        self.session_credential = (!credential.is_empty()).then(|| credential.to_string());
        if let Some(ctrl) = &self.controller {
            let mut guard = ctrl.lock().unwrap_or_else(|e| e.into_inner());
            guard.set_session_credential(self.session_credential.as_deref());
        }
    }

    /// Remember the quality TIDAL names. Only a quality that is named counts, as in TIDAL's
    /// `serverInfo` (`if (newQuality)`): an absent or empty one leaves the last as it was.
    pub(crate) fn remember_quality(&mut self, quality: Option<&str>) {
        if let Some(quality) = quality.filter(|q| !q.is_empty()) {
            self.session_quality = Some(quality.to_owned());
        }
    }

    /// The quality TIDAL last set, `None` before it set one.
    pub(crate) fn session_quality(&self) -> Option<&str> {
        self.session_quality.as_deref()
    }

    /// Build a receiver (WS server + mDNS advertiser) without touching `self`.
    ///
    /// The async work borrows nothing from `AppState`: the caller can run it
    /// without holding any lock and then hand the result to [`install_receiver`]
    /// in a synchronous step. This is what keeps the manager from being moved
    /// out of `AppState` across an await (the old `take()`/restore left a window
    /// where `connect` was `None` and concurrent calls could drop a manager).
    ///
    /// [`install_receiver`]: Self::install_receiver
    pub(crate) async fn build_receiver(
        config: ReceiverConfig,
    ) -> anyhow::Result<(ConnectReceiver, BridgeTx)> {
        ConnectReceiver::start(config).await
    }

    /// Install a freshly built receiver and route bridge events to it.
    /// Synchronous: no await, running entirely under the `AppState` lock.
    pub(crate) fn install_receiver(&mut self, receiver: ConnectReceiver, bridge_tx: BridgeTx) {
        self.receiver = Some(receiver);
        self.bridge_tx = Some(bridge_tx.clone());
        crate::connect::bridge::set_active(Some(bridge_tx));
    }

    /// Detach the active receiver (if any) and stop routing bridge events.
    /// Synchronous: the returned receiver must be `shutdown().await`ed by the
    /// caller outside the `AppState` lock.
    pub(crate) fn take_receiver(&mut self) -> Option<ConnectReceiver> {
        crate::connect::bridge::set_active(None);
        self.bridge_tx = None;
        self.receiver.take()
    }

    pub(crate) fn controller(&self) -> Option<&Arc<Mutex<TidalConnectController>>> {
        self.controller.as_ref()
    }

    pub(crate) fn is_receiver_active(&self) -> bool {
        self.receiver.is_some()
    }

    pub(crate) fn get_state_snapshot(&self) -> serde_json::Value {
        let mut snapshot = serde_json::json!({
            "devices": [],
            "isConnected": false,
            "receiverActive": self.receiver.is_some(),
        });

        if let Some(ref ctrl) = self.controller {
            let guard = ctrl.lock().unwrap_or_else(|e| e.into_inner());
            snapshot["devices"] =
                serde_json::to_value(guard.discovered_devices()).unwrap_or_default();
            snapshot["isConnected"] = serde_json::Value::Bool(guard.is_connected());

            if let Some((session_id, device, joined, connection)) = guard.session_info() {
                snapshot["session"] = serde_json::json!({
                    "sessionId": session_id,
                    "device": device,
                    "joined": joined,
                    "connection": connection,
                });
            }
            if let Some(media) = guard.last_media() {
                snapshot["media"] = serde_json::to_value(media).unwrap_or_default();
            }
            let player_state = guard.last_player_state();
            let progress = guard.last_progress();
            if player_state != crate::connect::types::PlayerState::Idle {
                snapshot["playerStatus"] = serde_json::json!({
                    "playerState": player_state,
                    "progress": progress,
                });
            }
        }

        snapshot
    }

    /// Tear down receiver + controller within `deadline` total graceful budget.
    pub(crate) async fn shutdown(&mut self, deadline: Duration) {
        // First, while the controller still tells a live session from none: each pending connect
        // is answered now, as the runtime's later drop of its task would do after CEF is gone.
        ipc::close_connect_flights();
        if let Some(mut receiver) = self.take_receiver() {
            receiver.shutdown(deadline).await;
        }
        let report = self.controller_tasks.shutdown(deadline).await;
        if !report.panicked.is_empty() {
            crate::vprintln!(
                "[connect] Controller task panics on shutdown: {:?}",
                report.panicked
            );
        }
        if let Some(ctrl) = self.controller.take() {
            ctrl.lock().unwrap_or_else(|e| e.into_inner()).shutdown();
        }
        crate::vprintln!("[connect] Shutdown complete");
    }
}

/// Applies the browser's events to the controller and posts the list to the page, until the
/// group's token ends it.
async fn relay_browser_events(
    ctrl: Arc<Mutex<TidalConnectController>>,
    mut events: mpsc::Receiver<BrowserEvent>,
    cancel: tokio_util::sync::CancellationToken,
) {
    while let Some(Some(event)) = cancel.run_until_cancelled(events.recv()).await {
        let devices = {
            let mut guard = ctrl.lock().unwrap_or_else(|e| e.into_inner());
            guard
                .handle_browser_event(event)
                .then(|| guard.discovered_devices().to_vec())
        };
        // A browse replays every cached device: only a change reaches the page.
        if let Some(devices) = devices {
            ipc::post_emit_with_data("connect.devices_received", &devices);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/connect.rs"]
mod tests;
