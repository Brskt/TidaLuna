//! The Bun processes of each plugin: a plugin that throws, freezes or floods its process takes down
//! only its own modules. A plugin has one per [`Reach`] its modules need, which end together.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard};

use super::barrier::Reach;
use super::ending::Retired;
use super::host::Host;
use super::live::Rx;
use crate::plugins::name::PluginName;

#[derive(Default)]
pub(crate) struct Hosts(Mutex<Table>);

#[derive(Default)]
struct Table {
    hosts: HashMap<(PluginName, Reach), Arc<Host>>,
    /// The app is leaving, and a registration still running would start a process nothing ends.
    closed: bool,
}

impl Hosts {
    fn table(&self) -> MutexGuard<'_, Table> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Returns the owner's live process of this reach, spawning one when it has none or its last one
    /// ended. The spawn runs under the table's lock: two registrations cannot both spawn, and no
    /// loser's process is left to leak.
    pub(crate) fn ensure(
        &self,
        owner: &PluginName,
        reach: Reach,
        spawn: impl FnOnce() -> anyhow::Result<Arc<Host>>,
    ) -> Result<Arc<Host>, String> {
        let mut table = self.table();
        if table.closed {
            return Err("the app is closing".to_string());
        }
        let key = (owner.clone(), reach);
        if let Some(host) = table.hosts.get(&key).filter(|host| host.is_live()) {
            return Ok(host.clone());
        }
        let host = spawn().map_err(|e| format!("Failed to start native runtime: {e}"))?;
        table.hosts.insert(key, host.clone());
        Ok(host)
    }

    pub(crate) fn send(
        &self,
        owner: &PluginName,
        reach: Reach,
        cmd: serde_json::Value,
    ) -> Result<Rx, String> {
        let host = self
            .table()
            .hosts
            .get(&(owner.clone(), reach))
            .cloned()
            .ok_or_else(|| "the plugin has no native process".to_string())?;
        host.send(cmd)
    }

    pub(crate) fn stop(&self, owner: &PluginName, why: Retired) {
        self.stop_where(|of| of == owner, why);
    }

    pub(crate) fn stop_all(&self, why: Retired) {
        self.stop_where(|_| true, why);
    }

    /// Ends every process and starts none after.
    pub(crate) fn close(&self) {
        self.table().closed = true;
        self.stop_all(Retired::AppExit);
    }

    /// The retirement runs after the table's lock is released: closing a host and killing its child
    /// take locks of their own.
    fn stop_where(&self, ends: impl Fn(&PluginName) -> bool, why: Retired) {
        let ended: Vec<Arc<Host>> = self
            .table()
            .hosts
            .extract_if(|(owner, _), _| ends(owner))
            .map(|(_, host)| host)
            .collect();
        for host in ended {
            host.retire(why);
        }
    }
}

#[cfg(test)]
#[path = "../../tests/unit/native_runtime/hosts.rs"]
mod tests;
