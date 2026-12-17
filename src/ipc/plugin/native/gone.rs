//! A plugin's Bun process ended without being asked to. Its modules went with it: nothing it
//! registered can be reached or unloaded any more, and its loads in the page are given up.

use super::{CleanupScope, clear_native_channels, clear_pending_trust};
use crate::app_state::with_state;
use crate::ipc::plugin::{inject, jsrt};
use crate::native_runtime::Gone;
use crate::plugins::name::PluginName;

/// Called once by the host, with none of its locks held. The registry goes first, in-flight
/// entries included: an attempt that reserved one can then send no register and mint no channel.
/// The plugin's other process goes with it, with no channel left to reach its modules. Then the open
/// trust prompts are abandoned as the system does, and the loads are given up.
pub(super) fn host_gone(owner: PluginName, why: Gone) {
    crate::vprintln!(
        "[NATIVE] Dropping the channels of '{}': its process ended ({why:?})",
        owner.as_str()
    );
    let scope = CleanupScope::Plugin(owner.clone());
    clear_native_channels(&scope);
    clear_pending_trust(&scope);

    // Named now, at the death: a load marked while the pass lock is awaited is a healthy reload.
    let Some((loads, ticket)) =
        with_state(|state| (state.plugin_manager.loads_of(&owner), state.ticket()))
    else {
        return;
    };
    if loads.is_empty() {
        return;
    }
    crate::state::rt_handle().spawn(async move {
        let given_up = jsrt::in_section(jsrt::Entry::Owed, move |pass| {
            for (url, load_id) in loads {
                if inject::stop_owed(pass, &url, load_id, ticket) {
                    // No other line here records the load being given up.
                    crate::vprintln!(
                        "[NATIVE] Gave up load {load_id} of {url}: its process stopped"
                    );
                    inject::undo_injection(&url, load_id);
                    inject::tell_stopped(pass, &url, inject::NATIVE_STOPPED);
                }
            }
        })
        .await;
        if let Err(e) = given_up {
            crate::verr!(
                "[NATIVE] The loads of '{}' were not given up after its process stopped: {e}",
                owner.as_str()
            );
        }
    });
}
