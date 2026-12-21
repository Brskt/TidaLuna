//! A Connect message in full for the log at `LOGS=3`, without what would let its reader act for the
//! account: tokens, credentials, and the query of a url, which signs it.

use std::borrow::Cow;

use serde_json::Value;

/// Formatted only when the level prints it.
pub(super) struct Dump<'a>(pub(super) &'a Value);

/// Longest text kept of one string.
const TEXT_MAX: usize = 400;

/// A field whose name holds one of these is written as its kind and size alone.
const SECRET_NAMES: [&str; 7] = [
    "auth",
    "token",
    "credential",
    "secret",
    "password",
    "header",
    "cookie",
];

impl std::fmt::Display for Dump<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", readable(self.0, true))
    }
}

fn is_secret_name(name: &str) -> bool {
    let name = name.to_ascii_lowercase();
    SECRET_NAMES.iter().any(|secret| name.contains(secret))
}

/// `value` with its secrets hidden. With `read_json`, a string holding JSON is read as such
/// (`customData`, an error's `description`).
fn readable(value: &Value, read_json: bool) -> Value {
    match value {
        Value::Object(fields) => fields
            .iter()
            .map(|(name, field)| {
                let shown = if is_secret_name(name) {
                    Value::String(hidden(field))
                } else {
                    readable(field, read_json)
                };
                (name.clone(), shown)
            })
            .collect(),
        Value::Array(items) => items.iter().map(|item| readable(item, read_json)).collect(),
        Value::String(text) => Value::String(readable_text(text, read_json)),
        plain => plain.clone(),
    }
}

fn hidden(value: &Value) -> String {
    match value {
        Value::Null => "<null>".to_string(),
        Value::String(text) => format!("<hidden, {} chars>", text.len()),
        Value::Object(fields) => {
            format!("<hidden, fields {:?}>", fields.keys().collect::<Vec<_>>())
        }
        Value::Array(items) => format!("<hidden, {} items>", items.len()),
        Value::Bool(_) | Value::Number(_) => "<hidden>".to_string(),
    }
}

/// JSON is read one layer deep, which bounds the stack whatever a peer nests. A url loses its
/// query and fragment. A text left unread that can carry a secret is hidden whole.
fn readable_text(text: &str, read_json: bool) -> String {
    if read_json
        && let Ok(inner @ (Value::Object(_) | Value::Array(_))) = serde_json::from_str(text)
    {
        return readable(&inner, false).to_string();
    }
    let kept = if text.contains("://") {
        crate::util::redact_url_query(text)
    } else {
        Cow::Borrowed(text)
    };
    // Parameters, unread JSON, a JWT (the base64 of `{"`) or a bearer value.
    if kept.contains(['=', '{'])
        || kept.contains("eyJ")
        || kept.to_ascii_lowercase().contains("bearer")
    {
        return format!("<hidden, {} chars>", text.len());
    }
    crate::util::truncate_str(&kept, TEXT_MAX).to_string()
}

#[cfg(test)]
#[path = "../../../tests/unit/connect/receiver/dump.rs"]
mod tests;
