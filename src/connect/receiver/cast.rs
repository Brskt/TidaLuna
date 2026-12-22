//! The cast this PC shows its listener: whether one is on, and from which device.

use std::net::Ipv4Addr;
use std::sync::atomic::{AtomicU64, Ordering};

use tokio::sync::{mpsc, watch};

use crate::connect::mdns::peer_name::{Found, Wanted};

/// Counted across receivers: an id handed to the page never names a later cast.
static LAST_ID: AtomicU64 = AtomicU64::new(0);

/// The key TIDAL knows a device by, under which the account's device list names it. Never logged.
#[derive(Clone, PartialEq, Eq, serde::Serialize)]
pub(crate) struct DeviceKey(String);

impl DeviceKey {
    pub(crate) fn new(key: &str) -> Self {
        Self(key.to_owned())
    }
}

impl std::fmt::Debug for DeviceKey {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("DeviceKey(hidden)")
    }
}

/// A cast as the page shows it. The page hands `id` back to end this cast and no other. It never
/// gets the session's own id, which is all a peer needs to resume or end the session.
#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize)]
pub(crate) struct Cast {
    pub(crate) id: u64,
    /// `None` until the device has given its name, and for one that gives none.
    pub(crate) name: Option<String>,
    /// For the page to look the name up, while the device has given none.
    pub(crate) device: Option<DeviceKey>,
}

/// The routing loop's side: follows the live session, tells the page of each change, and asks for
/// the device's name. Dropped, however the loop ends, it leaves no cast shown.
pub(super) struct CastBoard {
    session: Option<String>,
    shown: watch::Sender<Option<Cast>>,
    wanted: watch::Sender<Option<Wanted>>,
    found: mpsc::Receiver<Found>,
}

impl CastBoard {
    pub(super) fn new(
        wanted: watch::Sender<Option<Wanted>>,
        found: mpsc::Receiver<Found>,
    ) -> (Self, watch::Receiver<Option<Cast>>) {
        let (shown, reader) = watch::channel(None);
        let board = Self {
            session: None,
            shown,
            wanted,
            found,
        };
        (board, reader)
    }

    /// Whether `session`, the live one or none, is what the page already shows.
    pub(super) fn follows(&self, session: Option<&str>) -> bool {
        self.session.as_deref() == session
    }

    /// Shows the cast of `session`, or none. A phone back from a suspension is a new cast.
    pub(super) fn show(&mut self, session: Option<&str>, ip: Option<Ipv4Addr>) {
        self.session = session.map(str::to_owned);
        let cast = session.map(|_| Cast {
            id: LAST_ID.fetch_add(1, Ordering::Relaxed) + 1,
            name: None,
            device: None,
        });
        let wanted = cast
            .as_ref()
            .zip(ip)
            .map(|(cast, ip)| Wanted { cast: cast.id, ip });
        self.wanted.send_replace(wanted);
        self.publish(cast);
    }

    /// The next name found, `None` once nothing searches any more.
    pub(super) async fn next_found(&mut self) -> Option<Found> {
        self.found.recv().await
    }

    /// Names the cast shown. A name found for an earlier one is dropped.
    pub(super) fn name(&self, found: Found) {
        if self.shows(found.cast) {
            self.publish(Some(Cast {
                id: found.cast,
                name: Some(found.name),
                device: None,
            }));
        }
    }

    /// Gives the cast shown the key of its device, unless it has a name. The first key stays: a
    /// second phone joining the session does not rename the cast.
    pub(super) fn identify(&self, device: DeviceKey) {
        let unknown = self
            .shown
            .borrow()
            .clone()
            .filter(|cast| cast.name.is_none() && cast.device.is_none());
        if let Some(cast) = unknown {
            self.publish(Some(Cast {
                device: Some(device),
                ..cast
            }));
        }
    }

    pub(super) fn shows(&self, id: u64) -> bool {
        self.shown
            .borrow()
            .as_ref()
            .is_some_and(|cast| cast.id == id)
    }

    /// Stored before the page is told: it reads the cast back in answer.
    fn publish(&self, cast: Option<Cast>) {
        self.shown.send_replace(cast);
        crate::connect::ipc::post_emit("connect.receiver.cast_changed");
    }
}

impl Drop for CastBoard {
    fn drop(&mut self) {
        if self.session.is_some() {
            self.show(None, None);
        }
    }
}
