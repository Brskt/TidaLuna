//! Reading the parts of a command's payload. A refusal never shows a value: values carry tokens.

use crate::connect::types::ServerInfo;

/// Puts the `key` server info of `payload` in `slot`. Absent leaves the slot; one that does not
/// parse is logged without its value, which carries tokens, and leaves the slot too.
pub(super) fn adopt_server_info(
    slot: &mut Option<ServerInfo>,
    payload: &serde_json::Value,
    key: &str,
) -> bool {
    let Some(raw) = payload.get(key) else {
        return false;
    };
    match parse_payload::<ServerInfo>(raw) {
        Ok(info) => {
            *slot = Some(info);
            true
        }
        Err(fault) => {
            crate::verr!("[connect::queue] {key} refused, the one in place kept: {fault}");
            false
        }
    }
}

/// Parses a payload part as `T`. A refusal names the field and the kind of what stood there, never
/// its value: values carry tokens, and serde's own message quotes the value it choked on.
pub(super) fn parse_payload<'a, T: serde::Deserialize<'a>>(
    raw: &'a serde_json::Value,
) -> Result<T, String> {
    serde_path_to_error::deserialize(raw).map_err(|e| {
        let at = e.path().to_string();
        let message = e.inner().to_string();
        match message
            .strip_prefix("missing field `")
            .and_then(|rest| rest.split_once('`'))
        {
            Some((field, _)) => format!("{at}: no {field}"),
            None => format!("{at}: found {}", kind_at(raw, e.path())),
        }
    })
}

fn kind_at(raw: &serde_json::Value, path: &serde_path_to_error::Path) -> &'static str {
    use serde_path_to_error::Segment;
    let mut at = Some(raw);
    for segment in path.iter() {
        at = at.and_then(|value| match segment {
            Segment::Map { key } => value.get(key),
            Segment::Seq { index } => value.get(index),
            _ => None,
        });
    }
    at.map_or("nothing", kind)
}

fn kind(value: &serde_json::Value) -> &'static str {
    use serde_json::Value;
    match value {
        Value::Null => "null",
        Value::Bool(_) => "boolean",
        Value::Number(_) => "number",
        Value::String(_) => "string",
        Value::Array(_) => "array",
        Value::Object(_) => "object",
    }
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/payload.rs"]
mod tests;
