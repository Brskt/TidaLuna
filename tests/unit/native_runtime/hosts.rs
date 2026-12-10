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
    let h1 = table.ensure(&o, || detached(&o)).unwrap();
    h1.retire(Retired::Left);

    let h2 = table.ensure(&o, || detached(&o)).unwrap();
    assert!(
        !Arc::ptr_eq(&h1, &h2),
        "a stopped process is not handed out again"
    );

    table.stop(&o, Retired::Left);
    assert!(!h2.is_live());
}
