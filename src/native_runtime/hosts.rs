//! One Bun process per plugin: a plugin that throws, freezes or floods its process takes down only
//! its own modules.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::ending::Retired;
use super::host::Host;
use super::live::Rx;
use crate::plugins::name::PluginName;

#[derive(Default)]
pub(crate) struct Hosts(Mutex<HashMap<PluginName, Arc<Host>>>);

impl Hosts {
    fn table(&self) -> MutexGuard<'_, HashMap<PluginName, Arc<Host>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the owner's live process, spawning one when it has none or its last one ended. The
    /// spawn runs under the table's lock: two registrations cannot both spawn, and no loser's
    /// process is left to leak.
    pub(crate) fn ensure(
        &self,
        owner: &PluginName,
        spawn: impl FnOnce() -> anyhow::Result<Arc<Host>>,
    ) -> Result<Arc<Host>, String> {
        let mut table = self.table();
        if let Some(host) = table.get(owner).filter(|host| host.is_live()) {
            return Ok(host.clone());
        }
        let host = spawn().map_err(|e| format!("Failed to start native runtime: {e}"))?;
        table.insert(owner.clone(), host.clone());
        Ok(host)
    }

    pub(crate) fn send(&self, owner: &PluginName, cmd: serde_json::Value) -> Result<Rx, String> {
        let host = self
            .table()
            .get(owner)
            .cloned()
            .ok_or_else(|| "the plugin has no native process".to_string())?;
        host.send(cmd)
    }

    /// Ends the owner's process. The retirement runs after the table's lock is released: closing
    /// the host and killing its child take locks of their own.
    pub(crate) fn stop(&self, owner: &PluginName, why: Retired) {
        let host = self.table().remove(owner);
        if let Some(host) = host {
            host.retire(why);
        }
    }

    pub(crate) fn stop_all(&self, why: Retired) {
        let hosts: Vec<Arc<Host>> = self.table().drain().map(|(_, host)| host).collect();
        for host in hosts {
            host.retire(why);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/hosts.rs"]
mod tests;
