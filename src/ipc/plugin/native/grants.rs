//! What the stored and given trust answers say about each row of a registration. The scan, the
//! sentinel and the write each read it here, by row: a refusal is never asked again nor turned into
//! an allow, whatever name a plugin's sentinel spells.

use std::collections::HashMap;

use rusqlite::Connection;

use super::{
    NETWORK_MODULES, TRUST_ROWS, refuse_whole_rows, refused_module, row_modules, trust_module,
    trust_row,
};
use crate::native_runtime::Reach;

/// Where one row stands.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Standing {
    /// A module of the row is refused: never asked again, never turned into an allow.
    Refused,
    /// Every module of the row is allowed.
    Granted,
    Unanswered(Unanswered),
}

/// A row nothing answers yet, the only kind a dialog may ask. Only `TrustGrants` makes one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct Unanswered(&'static str);

impl Unanswered {
    pub(super) fn row(self) -> &'static str {
        self.0
    }
}

/// What a `TRUST_REQUIRED` sentinel amounts to.
#[derive(Debug, PartialEq, Eq)]
pub(super) enum Sentinel {
    /// Not a module any row asks for: a failure, answered as one.
    NotARow,
    Refused,
    /// The gate never throws for a module it was handed: the plugin threw this itself.
    Granted,
    Ask(Unanswered),
}

/// One registration's trust decisions, by module, every row whole.
#[derive(Debug, Default, PartialEq, Eq)]
pub(super) struct TrustGrants(HashMap<String, bool>);

impl TrustGrants {
    /// Only modules of `TRUST_ROWS` enter; nothing else reaches Bun. An older build stored a
    /// sentinel's own spelling: such a grant is dropped and its row asked again, such a refusal
    /// holds for the module it names. A refusal beats a grant whatever the order.
    pub(super) fn from_decisions(decisions: impl IntoIterator<Item = (String, bool)>) -> Self {
        let mut grants = HashMap::new();
        for (name, granted) in decisions {
            let module = if granted {
                trust_module(&name)
            } else {
                refused_module(&name)
            };
            if let Some(module) = module {
                *grants.entry(module.to_string()).or_insert(granted) &= granted;
            }
        }
        refuse_whole_rows(&mut grants);
        Self(grants)
    }

    /// `None` for a name that is no row.
    pub(super) fn standing(&self, row: &str) -> Option<Standing> {
        let (row, modules) = TRUST_ROWS.iter().find(|(name, _)| *name == row)?;
        Some(if modules.iter().any(|m| self.0.get(*m) == Some(&false)) {
            Standing::Refused
        } else if modules.iter().all(|m| self.0.get(*m) == Some(&true)) {
            Standing::Granted
        } else {
            Standing::Unanswered(Unanswered(row))
        })
    }

    /// The row first, then its standing: a sentinel spelled `fs/promises` once found no stored
    /// answer under that name, and reopened a refused `fs`.
    pub(super) fn judge(&self, module: &str) -> Sentinel {
        match trust_row(module).and_then(|row| self.standing(row)) {
            None => Sentinel::NotARow,
            Some(Standing::Refused) => Sentinel::Refused,
            Some(Standing::Granted) => Sentinel::Granted,
            Some(Standing::Unanswered(row)) => Sentinel::Ask(row),
        }
    }

    pub(super) fn record(&mut self, asked: &[Unanswered], answers: &[bool]) {
        for (row, &granted) in asked.iter().zip(answers) {
            for module in row_modules(row.row()) {
                self.0.insert((*module).to_string(), granted);
            }
        }
    }

    /// The process that may run this module: the one with the network as soon as a network module is
    /// allowed. No other row asks the OS for anything.
    pub(super) fn reach(&self) -> Reach {
        Reach::for_network(
            NETWORK_MODULES
                .iter()
                .any(|m| self.0.get(*m) == Some(&true)),
        )
    }

    /// What Bun's gate is handed: `null` when nothing was decided.
    pub(super) fn to_json(&self) -> serde_json::Value {
        if self.0.is_empty() {
            serde_json::Value::Null
        } else {
            serde_json::json!(self.0)
        }
    }
}

/// Write the answers to `asked` and return those that hold. The store is read again here, on the
/// actor every trust write runs on: a plugin can open two dialogs on one row, and an allow from the
/// second must not replace a refusal given in the first. `Err` only when the store cannot be read.
pub(super) fn save_answers(
    conn: &mut Connection,
    code_hash: &str,
    plugin: &str,
    asked: &[Unanswered],
    answers: &[bool],
) -> rusqlite::Result<Vec<bool>> {
    use crate::native_runtime::trust::{load_trust, save_trust_answers};
    let stored = TrustGrants::from_decisions(
        load_trust(conn, plugin, code_hash)?
            .into_iter()
            .map(|d| (d.module, d.granted)),
    );
    let held: Vec<bool> = asked
        .iter()
        .zip(answers)
        .map(|(row, &granted)| {
            granted && !matches!(stored.standing(row.row()), Some(Standing::Refused))
        })
        .collect();
    let decided: Vec<(&str, bool)> = asked
        .iter()
        .zip(&held)
        .flat_map(|(row, &granted)| row_modules(row.row()).iter().map(move |m| (*m, granted)))
        .collect();
    // A save that fails still lets the answers apply, for this session only: the next load asks
    // again. Logged ungated, as nothing else would tell.
    if let Err(e) = save_trust_answers(conn, code_hash, plugin, &decided) {
        crate::verr!("[NATIVE] Failed to save the trust answer of {plugin}: {e}");
    }
    Ok(held)
}

#[cfg(test)]
#[path = "../../../../tests/unit/ipc/plugin/native/grants.rs"]
mod tests;
