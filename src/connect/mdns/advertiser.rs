use md5::{Digest, Md5};
use mdns_sd::{DaemonEvent, ServiceDaemon, ServiceInfo};
use std::sync::Arc;

use super::daemon::OwnedDaemon;
use crate::connect::consts;

pub(crate) struct AdvertiseConfig {
    pub friendly_name: String,
    pub device_id: String,
    pub model_name: String,
    pub port: u16,
}

impl Default for AdvertiseConfig {
    fn default() -> Self {
        Self {
            friendly_name: format!(
                "TidaLunar: {}",
                gethostname::gethostname().to_string_lossy()
            ),
            device_id: generate_device_id(),
            model_name: "TidaLunar".to_string(),
            port: consts::WS_DEFAULT_PORT,
        }
    }
}

pub(crate) struct MdnsAdvertiser {
    daemon: OwnedDaemon,
    registered_fullname: Option<String>,
}

impl MdnsAdvertiser {
    /// Create with its own daemon.
    pub fn new() -> anyhow::Result<Self> {
        let daemon = OwnedDaemon::new()?;
        log_daemon_events(&daemon);
        Ok(Self {
            daemon,
            registered_fullname: None,
        })
    }

    /// Start advertising. If already active, stops first.
    pub fn start(&mut self, config: &AdvertiseConfig) -> anyhow::Result<()> {
        self.stop();

        // Validate TXT entries: each key=value must be UTF-8 and <= 255 bytes
        let fn_value = truncate_txt_value(&config.friendly_name, 200);

        let properties = [
            ("fn", fn_value.as_str()),
            ("id", config.device_id.as_str()),
            ("mn", config.model_name.as_str()),
            ("ca", "0"),
            ("ve", "1"),
        ];

        let hostname = format!("{}.local.", gethostname::gethostname().to_string_lossy());
        let instance_name = format!(
            "TidalConnect-{}",
            &config.device_id[..8.min(config.device_id.len())]
        );

        let service = ServiceInfo::new(
            consts::MDNS_SERVICE_TYPE,
            &instance_name,
            &hostname,
            "", // auto-detect IP
            config.port,
            properties.as_slice(),
        )?
        .enable_addr_auto();

        let fullname = service.get_fullname().to_string();
        self.daemon.register(service)?;
        self.registered_fullname = Some(fullname.clone());

        crate::vprintln!(
            "[connect::mdns] Advertising as '{}' on port {}",
            config.friendly_name,
            config.port
        );

        Ok(())
    }

    /// Stop advertising. Queues the goodbye packet (TTL=0) via unregister.
    pub fn stop(&mut self) {
        if let Some(fullname) = self.registered_fullname.take() {
            // `unregister` only queues the goodbye: the daemon thread sends it, or `Exit` does
            // for a service still registered
            if let Err(e) = self.daemon.unregister(&fullname) {
                crate::vprintln!("[connect::mdns] Goodbye not queued: {e}");
            }
            crate::vprintln!("[connect::mdns] Stopped advertising");
        }
    }

    /// Share the daemon for a bounded shutdown through `shutdown_daemon`; dropping the advertiser
    /// stops it too.
    pub(crate) fn daemon(&self) -> Arc<ServiceDaemon> {
        self.daemon.share()
    }
}

/// Log what the daemon announces, on which addresses, and the failures of its own thread: its
/// `monitor()` channel is the only place they surface. Subscribed before anything is registered:
/// the daemon takes its commands in order and announces on the `register` one.
fn log_daemon_events(daemon: &ServiceDaemon) {
    let events = match daemon.monitor() {
        Ok(events) => events,
        Err(e) => {
            crate::vprintln!("[connect::mdns] Daemon events unavailable: {}", e);
            return;
        }
    };
    // Ends once the daemon shuts down and drops its end of the channel.
    let spawned = std::thread::Builder::new()
        .name("mdns-events".into())
        .spawn(move || {
            while let Ok(event) = events.recv() {
                match event {
                    DaemonEvent::Announce(name, addrs) => {
                        crate::vprintln!("[connect::mdns] Announced {} on {}", name, addrs)
                    }
                    DaemonEvent::Error(e) => {
                        crate::verr!("[connect::mdns] Daemon error: {}", e)
                    }
                    DaemonEvent::NameChange(change) => crate::vprintln!(
                        "[connect::mdns] Name conflict: {} renamed to {}",
                        change.original,
                        change.new_name
                    ),
                    DaemonEvent::IpAdd(ip) => {
                        crate::vprintln2!("[connect::mdns] Interface address up: {}", ip)
                    }
                    DaemonEvent::IpDel(ip) => {
                        crate::vprintln2!("[connect::mdns] Interface address gone: {}", ip)
                    }
                    DaemonEvent::Respond(intf) => {
                        crate::vprintln3!("[connect::mdns] Answered a query on {}", intf)
                    }
                    other => crate::vprintln3!("[connect::mdns] Daemon event: {:?}", other),
                }
            }
        });
    if let Err(e) = spawned {
        crate::vprintln!("[connect::mdns] Daemon events not logged: {}", e);
    }
}

/// Generate a device ID from hostname using MD5 (matching the original binary behavior).
fn generate_device_id() -> String {
    let hostname = gethostname::gethostname().to_string_lossy().to_string();
    let mut hasher = Md5::new();
    hasher.update(hostname.as_bytes());
    let result = hasher.finalize();
    format!("{:032x}", u128::from_be_bytes(result.into()))
}

/// Truncate a string to fit within the DNS-SD TXT record limit (key=value <= 255 bytes).
fn truncate_txt_value(value: &str, max_bytes: usize) -> String {
    if value.len() <= max_bytes {
        return value.to_string();
    }
    // Truncate at a char boundary
    let mut end = max_bytes;
    while end > 0 && !value.is_char_boundary(end) {
        end -= 1;
    }
    value[..end].to_string()
}
