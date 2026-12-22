//! The name a casting device gives itself on the network.
//!
//! Connect carries none: every phone calls itself "TIDAL". An Apple device announces the name its
//! owner chose; it is matched here by the address the cast comes from. Android announces none.

use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use mdns_sd::{ServiceDaemon, ServiceEvent};
use tokio::sync::{mpsc, watch};
use tokio_util::sync::CancellationToken;

/// Apple's service, whose instance name is the device's.
const SERVICE: &str = "_companion-link._tcp.local.";

/// Longest a search waits for the device to answer.
const SEARCH: Duration = Duration::from_secs(5);

/// Rest between two searches: any peer on the network can start sessions in a loop, and each search
/// queries the whole network.
const REST: Duration = Duration::from_secs(1);

/// Longest name shown, in characters.
const NAME_MAX: usize = 64;

/// The cast to name and the address it comes from.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Wanted {
    pub(crate) cast: u64,
    pub(crate) ip: Ipv4Addr,
}

/// The name found for a cast, which may be over by now.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Found {
    pub(crate) cast: u64,
    pub(crate) name: String,
}

/// Names the casts it is asked about, the latest alone and one search at a time.
pub(crate) struct NameSearch {
    wanted: watch::Receiver<Option<Wanted>>,
    found: mpsc::Sender<Found>,
}

impl NameSearch {
    /// The search, where to ask it for a cast's name, and where the names found arrive.
    pub(crate) fn new() -> (Self, watch::Sender<Option<Wanted>>, mpsc::Receiver<Found>) {
        let (wanted_tx, wanted) = watch::channel(None);
        let (found, found_rx) = mpsc::channel(1);
        (Self { wanted, found }, wanted_tx, found_rx)
    }

    /// Searches through `daemon` until `cancel`, or until nobody asks any more.
    pub(crate) async fn run(self, daemon: Arc<ServiceDaemon>, cancel: CancellationToken) {
        cancel.run_until_cancelled(self.answer(&daemon)).await;
    }

    async fn answer(mut self, daemon: &ServiceDaemon) {
        let mut asked = self.wanted.changed().await;
        while asked.is_ok() {
            let wanted = *self.wanted.borrow_and_update();
            let Some(Wanted { cast, ip }) = wanted else {
                asked = self.wanted.changed().await;
                continue;
            };
            tokio::select! {
                again = self.wanted.changed() => asked = again,
                name = search(daemon, ip) => {
                    // The name itself is personal: only whether there is one is logged.
                    crate::vprintln!(
                        "[connect::mdns] Name of the casting device: {}",
                        if name.is_some() { "found" } else { "none given" }
                    );
                    if let Some(name) = name {
                        let _ = self.found.send(Found { cast, name }).await;
                    }
                    asked = self.wanted.changed().await;
                }
            }
            tokio::time::sleep(REST).await;
        }
    }
}

/// Stops the browse on drop: the search ended, timed out, or was superseded.
struct Browse<'a> {
    daemon: &'a ServiceDaemon,
    events: mdns_sd::Receiver<ServiceEvent>,
}

impl Drop for Browse<'_> {
    fn drop(&mut self) {
        let _ = self.daemon.stop_browse(SERVICE);
    }
}

/// The name announced from `ip`.
async fn search(daemon: &ServiceDaemon, ip: Ipv4Addr) -> Option<String> {
    let events = daemon
        .browse(SERVICE)
        .inspect_err(|e| crate::vprintln!("[connect::mdns] Name search refused: {e}"))
        .ok()?;
    let browse = Browse { daemon, events };
    let named = async {
        while let Ok(event) = browse.events.recv_async().await {
            if let ServiceEvent::ServiceResolved(info) = event
                && info.get_addresses_v4().contains(&ip)
            {
                return readable(&mdns_sd::instance_name_unescaped(info.get_fullname()));
            }
        }
        None
    };
    tokio::time::timeout(SEARCH, named).await.ok().flatten()
}

/// `raw` as the page may show it. Any machine on the network can send this text: control, bidi and
/// invisible characters go, and its length is bounded. The two joiners stay, for emoji and Persian.
fn readable(raw: &str) -> Option<String> {
    let plain = |c: char| !c.is_control() && !crate::logging::is_invisible_or_bidi(c);
    let kept: String = raw
        .chars()
        .filter(|&c| plain(c) || matches!(c, '\u{200C}' | '\u{200D}'))
        .take(NAME_MAX)
        .collect();
    let name = kept.trim();
    name.chars()
        .any(|c| plain(c) && !c.is_whitespace())
        .then(|| name.to_owned())
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/mdns/peer_name.rs"]
mod tests;
