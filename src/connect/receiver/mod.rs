pub(crate) mod cast;
pub(crate) mod client_comm;
pub(crate) mod dump;
mod metadata;
pub(crate) mod outbox;
pub(crate) mod playback;
pub(crate) mod queue;
mod routing;
pub(crate) mod session;
mod settle;
pub(crate) mod speaker_bridge;

use std::sync::Arc;
use std::time::Duration;

use tokio::sync::{mpsc, watch};

use crate::connect::mdns::advertiser::{AdvertiseConfig, MdnsAdvertiser};
use crate::connect::mdns::peer_name::NameSearch;
use crate::connect::runtime::TaskGroup;
use crate::connect::types::ReceiverConfig;
use crate::connect::ws::server::{ClientEvent, WsServer};

use crate::connect::bridge::{BridgeRx, BridgeTx};
use cast::{Cast, CastBoard};
use client_comm::ClientCommunicator;
use outbox::Outbox;
use playback::PlaybackController;
use queue::{ConnectHttp, QueueManager};
use routing::routing_loop;
use session::ReceiverSession;
use speaker_bridge::SpeakerBridge;

/// In-session graceful-shutdown budget (receiver toggled off, or orphan cleanup).
/// The exit path passes a shorter budget instead.
pub(crate) const SHUTDOWN_DEADLINE: Duration = Duration::from_secs(5);

pub(crate) struct ConnectReceiver {
    tasks: Arc<TaskGroup>,
    advertiser: Option<MdnsAdvertiser>,
    /// The cast shown, as the routing loop last set it.
    cast: watch::Receiver<Option<Cast>>,
    /// Taken by `start`, once there is a daemon to search through.
    name_search: Option<NameSearch>,
}

impl ConnectReceiver {
    pub async fn start(config: ReceiverConfig) -> anyhow::Result<(Self, BridgeTx)> {
        // Channels
        let (client_tx, client_rx) = mpsc::channel::<ClientEvent>(128);

        // WS server
        let server = WsServer::start(config.ws_port, client_tx).await?;

        let (mut receiver, bridge_tx) = Self::launch(server, client_rx, ConnectHttp::production())?;

        // Last, after every fallible step: a refused start leaves no daemon behind.
        receiver.advertiser = Self::advertise(&config);
        receiver.search_names();

        crate::vprintln!(
            "[connect::receiver] Started on port {} as '{}'",
            config.ws_port,
            config.friendly_name,
        );

        Ok((receiver, bridge_tx))
    }

    fn advertise(config: &ReceiverConfig) -> Option<MdnsAdvertiser> {
        let mut advertiser = MdnsAdvertiser::new()
            .inspect_err(|e| {
                crate::verr!(
                    "[connect::mdns] Advertiser unavailable, receiver not discoverable: {e}"
                );
            })
            .ok()?;
        let adv_config = AdvertiseConfig {
            friendly_name: config.friendly_name.clone(),
            model_name: config.model_name.clone(),
            port: config.ws_port,
            ..AdvertiseConfig::default()
        };
        if let Err(e) = advertiser.start(&adv_config) {
            crate::verr!(
                "[connect::receiver] mDNS advertise failed, receiver not discoverable: {}",
                e
            );
        }
        Some(advertiser)
    }

    /// Searches the names of the casting devices through the advertiser's daemon. Without one, or
    /// if the task is refused, a cast is shown unnamed.
    fn search_names(&mut self) {
        let search = self.name_search.take();
        if let Some((search, advertiser)) = search.zip(self.advertiser.as_ref()) {
            let run = search.run(advertiser.daemon(), self.tasks.cancel_token());
            if let Err(e) = self.tasks.spawn("receiver-peer-name", run) {
                crate::verr!("[connect::receiver] Casting devices will not be named: {e}");
            }
        }
    }

    /// The cast to show, `None` when no phone casts to this PC.
    pub(crate) fn cast(&self) -> Option<Cast> {
        self.cast.borrow().clone()
    }

    /// The services and the routing task over a started server. The queue's HTTP clients are
    /// taken as given so a test can point them at a server of its own.
    fn launch(
        server: WsServer,
        client_rx: mpsc::Receiver<ClientEvent>,
        http: ConnectHttp,
    ) -> anyhow::Result<(Self, BridgeTx)> {
        let tasks = Arc::new(TaskGroup::new());
        let cancel = tasks.cancel_token();

        let (bridge_tx, bridge_rx) = crate::connect::bridge::channel();

        // Services
        let outbox = Outbox::default();
        let session_mgr = ReceiverSession::new(outbox.clone());
        let bridge = SpeakerBridge::new();
        let playback_ctrl = PlaybackController::new(bridge, outbox.clone());
        let queue_mgr = QueueManager::new(http, outbox.clone());
        let client_comm = ClientCommunicator::new(server);
        let (name_search, wanted, found) = NameSearch::new();
        let (board, cast) = CastBoard::new(wanted, found);

        let routing_cancel = cancel.clone();
        tasks.spawn(
            "receiver-routing",
            routing_loop(
                client_comm,
                session_mgr,
                playback_ctrl,
                queue_mgr,
                board,
                outbox,
                Inlets {
                    bridge: bridge_rx,
                    clients: client_rx,
                },
                routing_cancel,
            ),
        )?;

        Ok((
            Self {
                tasks,
                advertiser: None,
                cast,
                name_search: Some(name_search),
            },
            bridge_tx,
        ))
    }

    /// Tear down WS server, mDNS advertiser and routing task. mDNS gets a fifth of
    /// `deadline`, then the TaskGroup all of it.
    pub async fn shutdown(
        &mut self,
        deadline: Duration,
    ) -> crate::connect::runtime::ShutdownReport {
        if let Some(ref mut adv) = self.advertiser.take() {
            adv.stop();
            let outcome =
                crate::connect::mdns::backend::shutdown_daemon(&adv.daemon(), deadline / 5).await;
            crate::vprintln!("[connect::receiver] mdns shutdown: {:?}", outcome);
        }

        // TaskGroup::shutdown cancels the shared token, waits for
        // cooperating tasks, aborts stragglers, and returns a classified
        // report. Panics are visible here because the project forces
        // `panic = "unwind"` (see runtime.rs const_assert).
        let report = self.tasks.shutdown(deadline).await;
        crate::vprintln!(
            "[connect::receiver] Shutdown report: graceful={:?} aborted={:?} panicked={:?}",
            report.graceful_completed,
            report.aborted,
            report.panicked,
        );
        report
    }
}

/// What the routing loop hears from: this host's player and page, and the phones.
struct Inlets {
    bridge: BridgeRx,
    clients: mpsc::Receiver<ClientEvent>,
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/receiver.rs"]
mod tests;
