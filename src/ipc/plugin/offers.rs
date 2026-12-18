//! The versions offered on a plugin's card, its Update button: what the source serves when the
//! launch only looks or has moved past the version offered, and a rolled-back version under the
//! same setting. Kept for this process only: the next launch looks again.

use crate::app_state::IpcCallback;
use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};

/// A version a plugin's source serves that is not the stored one.
#[derive(Clone, Debug, PartialEq, serde::Serialize)]
pub(super) struct Offered {
    /// The code's hash, the one the stored row and `plugin.check_hash` carry.
    pub(super) hash: String,
    pub(super) manifest: String,
    /// [`crate::plugins::store::version_token`] of this version: `plugin.update` takes it back to
    /// store this version and no other.
    pub(super) token: String,
}

#[derive(Default)]
pub(super) struct Offers(Mutex<HashMap<String, Offered>>);

impl Offers {
    pub(super) fn offer(&self, url: &str, offered: Offered) {
        self.lock().insert(url.to_string(), offered);
    }

    pub(super) fn withdraw(&self, url: &str) {
        self.lock().remove(url);
    }

    pub(super) fn withdraw_all(&self) {
        self.lock().clear();
    }

    /// The offers of the urls still installed: one a withdrawal missed never shows again.
    pub(super) fn of(&self, installed: &[String]) -> Vec<(String, Offered)> {
        let offers = self.lock();
        installed
            .iter()
            .filter_map(|url| Some((url.clone(), offers.get(url)?.clone())))
            .collect()
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, HashMap<String, Offered>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }
}

pub(super) static OFFERS: LazyLock<Offers> = LazyLock::new(Offers::default);

/// Admission source of the offers read. Not a url, unlike each plugin's own: a flood of this
/// channel spends its own allowance, never the page's reads.
const OFFERS_SOURCE: &str = "<pending updates>";

/// `plugin.pending_updates`: the offers of the installed plugins, read again by the page at load
/// and on each `jsrt.plugin_update_found`, which names a url and carries nothing a script could forge.
pub(super) fn handle_plugin_pending_updates(callback: IpcCallback) {
    super::plugin_db::answer_from_db(OFFERS_SOURCE, crate::db::UNWEIGHED, callback, |pc, _| {
        answer(&OFFERS, crate::plugins::store::stored_urls(pc))
    });
}

/// The rows of `offers` for the urls `installed` holds. A failed read is an error, never an empty
/// list: the page would take it as no offer left and hide every Update button.
fn answer(offers: &Offers, installed: rusqlite::Result<Vec<String>>) -> Result<String, String> {
    let installed = installed.map_err(|e| format!("DB error: {e}"))?;
    let rows = offers
        .of(&installed)
        .into_iter()
        .map(|(url, offered)| {
            serde_json::json!({
                "url": url,
                "hash": offered.hash,
                "manifest": offered.manifest,
                "token": offered.token,
            })
        })
        .collect();
    Ok(serde_json::Value::Array(rows).to_string())
}
