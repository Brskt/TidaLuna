use std::collections::HashSet;
use std::net::{IpAddr, Ipv4Addr};

use mdns_sd::ServiceEvent;
use tokio::sync::mpsc;

use super::daemon::OwnedDaemon;
use crate::connect::consts;
use crate::connect::failure_latch::FailureLatch;
use crate::connect::types::{DeviceType, MdnsDevice};

pub(crate) enum BrowserEvent {
    DeviceFound(MdnsDevice),
    DeviceRemoved { fullname: String },
}

pub(crate) struct MdnsBrowser {
    daemon: OwnedDaemon,
    event_tx: mpsc::Sender<BrowserEvent>,
    browse_task: Option<tokio::task::JoinHandle<()>>,
}

impl MdnsBrowser {
    /// Create with its own daemon, stopped when the browser is dropped.
    pub fn new(event_tx: mpsc::Sender<BrowserEvent>) -> anyhow::Result<Self> {
        Ok(Self {
            daemon: OwnedDaemon::new()?,
            event_tx,
            browse_task: None,
        })
    }

    /// Start discovery. If already running, stops first then restarts.
    pub fn start_discovery(&mut self) -> anyhow::Result<()> {
        self.stop_discovery();

        let receiver = self.daemon.browse(consts::MDNS_SERVICE_TYPE)?;
        let tx = self.event_tx.clone();

        let rt = crate::state::RT_HANDLE
            .get()
            .ok_or_else(|| anyhow::anyhow!("Tokio runtime not available"))?;
        let handle = rt.spawn(async move {
            let local_ips = local_ipv4s();

            while let Ok(event) = receiver.recv_async().await {
                match event {
                    ServiceEvent::ServiceResolved(info) => {
                        if is_own(&info.get_addresses_v4(), &local_ips) {
                            continue;
                        }
                        // A snapshot that no longer names a way in takes a listed device off.
                        let event = match device_from(&info) {
                            Some(device) => BrowserEvent::DeviceFound(device),
                            None => BrowserEvent::DeviceRemoved {
                                fullname: info.get_fullname().to_string(),
                            },
                        };
                        let _ = tx.send(event).await;
                    }
                    ServiceEvent::ServiceRemoved(_service_type, fullname) => {
                        // Use fullname as key (TXT id != instance name)
                        let _ = tx.send(BrowserEvent::DeviceRemoved { fullname }).await;
                    }
                    ServiceEvent::SearchStarted(_) => {
                        crate::vprintln!("[connect::mdns] Discovery started");
                    }
                    ServiceEvent::SearchStopped(_) => {
                        crate::vprintln!("[connect::mdns] Discovery stopped");
                        break;
                    }
                    ServiceEvent::ServiceFound(_, _) => {
                        // Wait for ServiceResolved for full details
                    }
                    _ => {}
                }
            }
        });

        self.browse_task = Some(handle);
        Ok(())
    }

    /// True while a browse is running; one that ended on its own (`SearchStopped`) is not.
    pub fn is_discovering(&self) -> bool {
        self.browse_task
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    }

    /// Stop discovery. Only stops browse, does not shut down the daemon.
    pub fn stop_discovery(&mut self) {
        if let Some(handle) = self.browse_task.take() {
            let _ = self.daemon.stop_browse(consts::MDNS_SERVICE_TYPE);
            handle.abort();
        }
    }

    /// Refresh: stop then restart.
    pub fn refresh(&mut self) -> anyhow::Result<()> {
        self.stop_discovery();
        self.start_discovery()
    }
}

/// Cap on peer-supplied mDNS TXT fields (`fn`/`id`); a malicious advertiser
/// fully controls these: bound their length.
const MAX_DEVICE_FIELD_BYTES: usize = 256;

/// Addresses kept per device, the best first. A peer names as many as it likes, and the list
/// travels to the page on every change.
const MAX_ADDRESSES_PER_DEVICE: usize = 8;

/// An address a device can be dialled at: none of `0/8`, loopback, multicast or `240/4`
/// (broadcast included), ranges no unicast peer answers on.
fn dialable(ip: Ipv4Addr) -> bool {
    let first = ip.octets()[0];
    first != 0 && first < 240 && !ip.is_loopback() && !ip.is_multicast()
}

/// The device an announcement describes, `None` when it names no way in: no dialable address,
/// or port 0. Addresses come in a set whose order changes from one snapshot to the next; sorted,
/// link-local last, an unchanged device compares equal and is dialled at the same address.
fn device_from(info: &mdns_sd::ResolvedService) -> Option<MdnsDevice> {
    let port = info.get_port();
    if port == 0 {
        return None;
    }
    let mut ips: Vec<Ipv4Addr> = info
        .get_addresses_v4()
        .into_iter()
        .filter(|ip| dialable(*ip))
        .collect();
    if ips.is_empty() {
        return None;
    }
    ips.sort_by_key(|ip| (ip.is_link_local(), *ip));
    ips.truncate(MAX_ADDRESSES_PER_DEVICE);

    let friendly_name = crate::util::truncate_str(
        info.get_property_val_str("fn").unwrap_or("Unknown"),
        MAX_DEVICE_FIELD_BYTES,
    )
    .to_string();
    let id = crate::util::truncate_str(
        info.get_property_val_str("id").unwrap_or_default(),
        MAX_DEVICE_FIELD_BYTES,
    )
    .to_string();

    Some(MdnsDevice {
        addresses: ips.iter().map(Ipv4Addr::to_string).collect(),
        friendly_name,
        fullname: info.get_fullname().to_string(),
        id,
        port,
        device_type: DeviceType::TidalConnect,
    })
}

/// Read at every browse start, which TIDAL's picker repeats every 7 s.
static INTERFACES_FAILURE: FailureLatch = FailureLatch::new();

/// The IPv4 addresses of this machine's interfaces, as TIDAL's desktop controller reads them
/// (`networkInterfaces()`) to keep its own receiver off its list.
fn local_ipv4s() -> Vec<Ipv4Addr> {
    match if_addrs::get_if_addrs() {
        Ok(interfaces) => {
            INTERFACES_FAILURE.recovered();
            interfaces
                .iter()
                .filter_map(|interface| match interface.ip() {
                    IpAddr::V4(ip) => Some(ip),
                    IpAddr::V6(_) => None,
                })
                .collect()
        }
        Err(e) => {
            INTERFACES_FAILURE.failed(format_args!(
                "[connect::mdns] Local interfaces unreadable, own receiver may be listed: {e}"
            ));
            Vec::new()
        }
    }
}

/// A receiver announced from one of this machine's own addresses: ours, or another on the same
/// host, which TIDAL's desktop controller leaves off its list too.
fn is_own(announced: &HashSet<Ipv4Addr>, local: &[Ipv4Addr]) -> bool {
    local.iter().any(|ip| announced.contains(ip))
}
