use super::uninstall::handle_plugin_uninstall;
use super::{ipc_callback_err, ipc_callback_ok};
use crate::app_state::{IpcCallback, IpcMessage};
use rusqlite::Connection;

/// The source the database admits the page's unattributed reads under: every caller without a
/// plugin's capability shares it.
pub(super) const PAGE: &str = "";

pub(super) fn handle_plugin_storage(msg: IpcMessage, plugin_id: &str, callback: IpcCallback) {
    // The storage namespace is the caller's url, never argument 0: that named a namespace with no
    // check the caller owned it. Taken from the gate's resolution rather than resolved a second
    // time, which could answer differently and silently move the write.
    let ns = plugin_id.to_string();
    let channel = msg.channel.clone();
    let weight = msg.raw_len;
    answer_from_db(plugin_id, weight, callback, move |pc, _| {
        match channel.as_str() {
            "plugin.storage.get" => {
                let key = msg.arg(1);
                match crate::plugins::store::storage_get(pc, &ns, key) {
                    Some(val) => {
                        Ok(serde_json::to_string(&val).unwrap_or_else(|_| "null".to_string()))
                    }
                    None => Ok("null".to_string()),
                }
            }
            "plugin.storage.set" => {
                let key = msg.arg(1);
                let value = msg.arg(2);
                crate::plugins::store::storage_set(pc, &ns, key, value)
                    .map(|()| "true".to_string())
                    .map_err(|e| e.to_string())
            }
            "plugin.storage.del" => {
                let key = msg.arg(1);
                crate::plugins::store::storage_del(pc, &ns, key)
                    .map(|()| "true".to_string())
                    .map_err(|e| e.to_string())
            }
            "plugin.storage.keys" => {
                let keys = crate::plugins::store::storage_keys(pc, &ns);
                Ok(serde_json::to_string(&keys).unwrap_or_else(|_| "[]".to_string()))
            }
            _ => Err(format!("Unknown plugin channel: {}", channel)),
        }
    });
}

pub(super) fn handle_plugin_db(msg: IpcMessage, callback: IpcCallback) {
    let channel = msg.channel.clone();

    if channel == "plugin.uninstall" || channel == "plugin.uninstall_all" {
        handle_plugin_uninstall(channel, msg.arg(0).to_string(), callback);
        return;
    }

    let weight = msg.raw_len;
    answer_from_db(PAGE, weight, callback, move |pc, _| {
        match channel.as_str() {
            "plugin.list" => {
                let plugins =
                    crate::plugins::store::list(pc).map_err(|e| format!("DB error: {e}"))?;
                Ok(serde_json::to_string(&plugins).unwrap_or_else(|_| "[]".to_string()))
            }
            "plugin.cleanup_failed_install" => {
                let url = msg.arg(0);
                // Triple guard: enabled=0 AND ever_dispatched=0
                let (enabled, ever_dispatched): (bool, bool) = pc
                .query_row(
                    "SELECT enabled, ever_dispatched FROM plugins WHERE url = ?1 AND installed = 1",
                    rusqlite::params![url],
                    |row| Ok((row.get::<_, i32>(0)? != 0, row.get::<_, i32>(1)? != 0)),
                )
                .unwrap_or((true, true));
                if enabled {
                    return Err("Cannot cleanup: plugin is currently enabled.".to_string());
                }
                if ever_dispatched {
                    return Err(
                    "Cannot cleanup: plugin code was previously dispatched. Use plugin.uninstall instead."
                        .to_string(),
                );
                }
                crate::plugins::store::uninstall(pc, url)
                    .map(|()| "true".to_string())
                    .map_err(|e| e.to_string())
            }
            _ => Err(format!("Unknown plugin channel: {}", channel)),
        }
    });
}

/// The answer a queued database operation owes the renderer. Dropped unanswered (queue full,
/// operation panicked, actor gone), it answers 503; CEF keeps a query open until something
/// answers it, and the page's promise stays pending with it.
struct Reply(Option<Answer>);

type Answer = Box<dyn FnOnce(Result<String, (i32, String)>) + Send>;

impl Reply {
    fn new(answer: impl FnOnce(Result<String, (i32, String)>) + Send + 'static) -> Self {
        Self(Some(Box::new(answer)))
    }

    fn give(mut self, outcome: Result<String, (i32, String)>) {
        if let Some(answer) = self.0.take() {
            answer(outcome);
        }
    }
}

impl Drop for Reply {
    fn drop(&mut self) {
        if let Some(answer) = self.0.take() {
            answer(Err((503, "the database did not run the operation".into())));
        }
    }
}

/// Runs `op` on the actor and answers the renderer with its result, once `source` is admitted for
/// a request of `weight` bytes. The request is refused at once if `source` is not admitted or the
/// queue is full.
///
/// Queued rather than called: the IPC handlers calling this run on the CEF UI thread, where
/// waiting on the actor freezes rendering and input for the whole round trip. The actor answers
/// the renderer from its own thread, the callback marshalling back to the UI thread by itself.
pub(super) fn answer_from_db(
    source: &str,
    weight: usize,
    callback: IpcCallback,
    op: impl FnOnce(&mut Connection, &mut Connection) -> Result<String, String> + Send + 'static,
) {
    let db = crate::state::db();
    let ticket = match db.admit(source, weight) {
        Ok(ticket) => ticket,
        Err(refusal) => {
            ipc_callback_err(&callback, 503, &refusal.to_string());
            return;
        }
    };
    let reply = Reply::new(move |outcome| match outcome {
        Ok(json) => ipc_callback_ok(&callback, &json),
        Err((code, why)) => ipc_callback_err(&callback, code, &why),
    });
    // Not queued (queue full, actor stopped): the closure drops with its ticket and its reply.
    // The reply, once dropped unanswered, answers 503.
    db.try_post(move |plugins, settings| {
        let _admitted = ticket;
        reply.give(op(plugins, settings).map_err(|why| (500, why)));
    });
}

#[cfg(test)]
#[path = "../../../tests/unit/ipc/plugin/plugin_db.rs"]
mod tests;
