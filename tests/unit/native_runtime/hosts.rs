//! Tests for `src/native_runtime/hosts.rs`, attached to it by `#[path]`. The hosts are detached:
//! no process, only the table's rules.

use super::*;
use crate::native_runtime::Host;

fn owner(raw: &str) -> PluginName {
    PluginName::parse(raw).unwrap()
}

fn detached(o: &PluginName) -> anyhow::Result<Arc<Host>> {
    Ok(Host::detached(o.clone(), Arc::new(|_| {})))
}

// A command to a process that is gone would wait for an answer nothing reads.
#[test]
fn a_closed_host_is_replaced_not_served() {
    let o = owner("Closed");
    let table = Hosts::default();
    let h1 = table.ensure(&o, Reach::Nothing, || detached(&o)).unwrap();
    h1.retire(Retired::Left);

    let h2 = table.ensure(&o, Reach::Nothing, || detached(&o)).unwrap();
    assert!(
        !Arc::ptr_eq(&h1, &h2),
        "a stopped process is not handed out again"
    );

    table.stop(&o, Retired::Left);
    assert!(!h2.is_live());
}

// Served the other one, a module with no network grant would run where the network is open. Left
// running, it would hold modules no channel reaches.
#[test]
fn a_plugins_two_processes_stay_apart_and_end_together() {
    let o = owner("Both");
    let table = Hosts::default();
    let start = |reach| table.ensure(&o, reach, || detached(&o)).unwrap();
    let (closed, open) = (start(Reach::Nothing), start(Reach::Network));
    assert!(!Arc::ptr_eq(&closed, &open));

    table.stop(&o, Retired::Left);

    assert!(!closed.is_live() && !open.is_live());
}

// A registration still running as the app leaves would start a process nothing ends.
#[test]
fn a_closed_table_starts_nothing() {
    let table = Hosts::default();
    table.close();
    let start = || panic!("a process was started");
    assert!(table.ensure(&owner("Late"), Reach::Network, start).is_err());
}
