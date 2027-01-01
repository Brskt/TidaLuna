//! Which modules a registration needs the user's answer for, and the dialog that asks for it.

use super::RegisterAttempt;
use crate::ipc::plugin::native::grants::{Unanswered, save_answers};
use crate::ipc::plugin::native::{PENDING_TRUST, TRUST_ROWS, trust_row};
use crate::ipc::plugin::trust_prompt::recordable;
use crate::native_runtime::Host;

/// The rows `code` names in a literal `require`, from a scan Bun runs without
/// evaluating anything. A hint: a scan that fails or misses a name leaves it to the sentinel,
/// one row at a time, and the gate in Bun decides what loads either way.
pub(super) async fn scanned_rows(runtime: &Host, code: &str) -> Vec<&'static str> {
    let Ok(rx) = runtime.send(serde_json::json!({ "type": "scan", "code": code })) else {
        return Vec::new();
    };
    let Ok(Ok(response)) = rx.await else {
        return Vec::new();
    };
    let found: Vec<&'static str> = response
        .get("required")
        .and_then(|v| v.as_array())
        .into_iter()
        .flatten()
        .filter_map(|v| v.as_str())
        .filter_map(trust_row)
        .collect();
    TRUST_ROWS
        .iter()
        .map(|(row, _)| *row)
        .filter(|row| found.contains(row))
        .collect()
}

pub(super) fn row_names(rows: &[Unanswered], separator: &str) -> String {
    rows.iter()
        .map(|row| row.row())
        .collect::<Vec<_>>()
        .join(separator)
}

/// Ask the user about `rows`, record the answers and fold them into the attempt's grants. Returns
/// the answers that hold (an allow the store turned down stays a refusal); `None` when the prompt
/// ended unanswered (closed, abandoned, never shown): nothing recorded, the next load asks again.
pub(super) async fn ask_trust(
    attempt: &mut RegisterAttempt,
    rows: &[Unanswered],
) -> Option<Vec<bool>> {
    // Until the caller has dispatched what comes next, the ack watchdog waits on the user.
    let _user = attempt.progress.as_ref().map(|progress| progress.wait());
    // Attempts of one load asking the same rows share a dialog. The dialog answers the prompt it
    // was opened for and no other; a prompt of another load is abandoned and re-opened.
    let entered = PENDING_TRUST.enter(
        attempt.reservation.module(),
        &row_names(rows, ","),
        attempt.load_id,
    );
    let mut waiting = entered.waiting;
    if let Some(answerer) = entered.answerer {
        let names: Vec<&'static str> = rows.iter().map(|row| row.row()).collect();
        let dialog_rx = crate::ui::trust_dialog::show_trust_dialog(
            attempt.reservation.module(),
            &names,
            &attempt.manifest_json,
        );
        let count = rows.len();
        // The answer is broadcast without ending the prompt: late attempts of the load still
        // dedup against it. The prompt ends once the decision is written.
        crate::state::rt_handle().spawn(async move {
            match dialog_rx.await {
                Ok(crate::ui::trust_dialog::TrustReply::Answered(answers))
                    if answers.len() == count =>
                {
                    answerer.answer(answers)
                }
                // Closed, a malformed answer, or a window gone away: nobody decided anything.
                _ => answerer.withdraw(),
            }
        });
    }

    let Some(answers) = recordable(waiting.decide().await) else {
        PENDING_TRUST.finish(&waiting);
        crate::vprintln!(
            "[NATIVE] Trust prompt for '{}' -> {} ended unanswered",
            attempt.reservation.module(),
            row_names(rows, ", ")
        );
        return None;
    };

    // Recorded in one closure: a reinstall lands before every row of the answer or after all of them.
    let held = {
        let hash = attempt.code_hash.clone();
        let plugin = attempt.reservation.module().to_string();
        let asked = rows.to_vec();
        let clicked = answers.to_vec();
        let gate = waiting.gate();
        // Awaited: the dedup key below may only go once this write is committed, or a later caller
        // would find neither key nor row and prompt again. No queue a plugin filled can refuse a
        // user's decision; the attempt bound caps how many one click queues.
        let write = move |_: &mut rusqlite::Connection, conn: &mut rusqlite::Connection| {
            // Checked on the actor, where an uninstall or a reinstall also runs: either
            // abandoned the prompt first or clears the rows after. On the waiter's side, a
            // grant read before it would be written after it.
            if !gate.is_open() {
                return None;
            }
            // Unreadable, the store is not written: the answer applies for this session only and
            // the next load asks again, as for a save that fails.
            Some(
                save_answers(conn, &hash, &plugin, &asked, &clicked).unwrap_or_else(|e| {
                    crate::verr!("[NATIVE] Could not read the trust of {plugin} to save it: {e}");
                    clicked
                }),
            )
        };
        match crate::state::db().write_decided(write).await {
            Ok(held) => held,
            Err(dropped) => {
                // The actor stopped or the write panicked. The key still goes below: dropping it
                // makes the next caller re-prompt, as an unsaved decision must; keeping it would
                // dedup that caller against a grant nothing recorded.
                crate::verr!("[NATIVE] Trust write did not run: {dropped}");
                Some(answers.to_vec())
            }
        }
    };
    PENDING_TRUST.finish(&waiting);
    // Abandoned between the answer and the write: nothing was recorded.
    let held = held.filter(|_| waiting.gate().is_open())?;
    for (row, (&clicked, &kept)) in rows.iter().zip(answers.iter().zip(&held)) {
        if clicked && !kept {
            crate::verr!(
                "[NATIVE] Kept the stored refusal of '{}' -> {}: an allow from an older dialog",
                attempt.reservation.module(),
                row.row()
            );
        }
    }
    attempt.trust_grants.record(rows, &held);
    Some(held)
}
