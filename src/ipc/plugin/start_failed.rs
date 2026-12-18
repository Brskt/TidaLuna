//! A load whose top level threw, told by its wrapper's failure ack: the version an update replaced
//! comes back as the stored one, as in the original app. Nothing is restarted: the plugin runs
//! again at the next launch, or once turned off and on.

use super::jsrt::{Entry, PassGuard, in_section};
use super::offers::{OFFERS, Offered};
use crate::app_state::{Ticket, eval_js};
use crate::plugins::store::{FailedVersion, RollbackOutcome};

/// Longest failure message a card shows, in chars.
const REASON_MAX: usize = 300;

/// What became of the stored version after its load threw.
#[derive(Debug, PartialEq)]
pub(super) enum Restore {
    /// The previous version is the stored one again.
    Restored(FailedVersion),
    /// The previous version could not be stored back, for this reason.
    Blocked(String),
    /// Nothing put back: none kept, the failed code is not the stored one, the plugin is gone, or
    /// the store failed.
    Nothing,
}

impl Restore {
    pub(super) fn of(outcome: RollbackOutcome) -> Self {
        match outcome {
            RollbackOutcome::Restored(failed) => Self::Restored(failed),
            RollbackOutcome::Blocked(why) => Self::Blocked(why),
            RollbackOutcome::NothingKept | RollbackOutcome::Superseded | RollbackOutcome::Gone => {
                Self::Nothing
            }
        }
    }
}

/// The plugin's own words, bounded and on one line: a card is no place for its whole stack.
pub(super) fn bounded_reason(raw: &str) -> String {
    let line: String = raw
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(REASON_MAX)
        .collect();
    match line.trim() {
        "" => "it threw while starting".to_string(),
        trimmed => trimmed.to_string(),
    }
}

/// The card's line for a version that failed and was rolled back.
pub(super) fn rolled_back_note(version: Option<&str>, reason: &str) -> String {
    let what = version.map_or_else(
        || "The update".to_string(),
        |v| format!("The update to {v}"),
    );
    format!(
        "{what} failed to start: {reason}. The previous version is back and runs from the next \
         launch, or once the plugin is turned off and on."
    )
}

/// A manifest's `version`, when it names one.
fn version_of(manifest: &str) -> Option<String> {
    serde_json::from_str::<serde_json::Value>(manifest)
        .ok()?
        .get("version")?
        .as_str()
        .map(str::to_string)
}

/// The failure ack of `load_id`, accepted by the manager: `ran` is the code that threw.
pub(super) async fn run(
    url: String,
    load_id: u64,
    ticket: Ticket,
    ran: Option<String>,
    reason: String,
) {
    // What the dead load registered before it threw.
    eval_js(&crate::plugins::PluginManager::generate_unload_js(
        &url, load_id,
    ));
    let done = in_section(Entry::Owed, move |pass| {
        // A page change, the exit or a newer load of the url since: nothing is owed.
        if !super::inject::stop_owed(pass, &url, load_id, ticket) {
            return;
        }
        let restore = match ran {
            Some(ran) => restore(&url, ran),
            None => Restore::Nothing,
        };
        announce(pass, &url, &reason, restore);
    })
    .await;
    if let Err(e) = done {
        crate::verr!("[PLUGIN] Failed start's card not updated: {e}");
    }
}

/// The rollback, and with the launch set to only look, the failed version offered again: the
/// user may try it once more, as in the original app.
fn restore(url: &str, ran: String) -> Restore {
    let key = url.to_string();
    let done = crate::state::db().call(move |pc, sc| {
        let outcome = crate::plugins::store::rollback(pc, &key, &ran);
        (outcome, crate::settings::load_plugin_update_at_boot(sc))
    });
    match done {
        (Ok(outcome), update_at_boot) => {
            let restore = Restore::of(outcome);
            if let Restore::Restored(failed) = &restore
                && !update_at_boot
            {
                let offered = Offered {
                    hash: failed.hash.clone().unwrap_or_default(),
                    manifest: failed.manifest.clone(),
                    token: failed.token.clone(),
                };
                OFFERS.offer(url, offered);
            }
            restore
        }
        (Err(e), _) => {
            crate::verr!("[PLUGIN] '{url}' not rolled back: DB error: {e}");
            Restore::Nothing
        }
    }
}

fn announce(pass: &PassGuard, url: &str, reason: &str, restore: Restore) {
    match restore {
        Restore::Restored(failed) => {
            let note = rolled_back_note(version_of(&failed.manifest).as_deref(), reason);
            crate::vprintln!("[PLUGIN] '{url}' rolled back: {reason}");
            crate::app_state::emit_ipc_event_with_args("jsrt.plugin_rolled_back", &[url, &note]);
        }
        Restore::Blocked(why) => super::inject::tell_stopped(
            pass,
            url,
            &format!("Not loaded: {reason}. The previous version could not come back: {why}"),
        ),
        Restore::Nothing => {
            super::inject::tell_stopped(pass, url, &format!("Not loaded: {reason}"))
        }
    }
}
