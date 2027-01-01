//! The JS that Rust runs in the page, and the escaping of the values spliced into it.

use cef::*;

use super::with_state;

pub(crate) fn exec_js_on_frame(frame: &Frame, js: &str) {
    let code = CefString::from(js);
    let url = CefString::from("");
    frame.execute_java_script(Some(&code), Some(&url), 0);
}

/// Dispatch JS to the renderer's main frame; false if no frame. Targeting the main
/// frame regardless of origin is safe: payloads are injection-safe and secret-free,
/// and subframe-drivable channels are gated upstream.
pub(crate) fn eval_js(js: &str) -> bool {
    let browser = with_state(|state| state.browser.clone());
    if let Some(Some(browser)) = browser
        && let Some(frame) = browser.main_frame()
    {
        exec_js_on_frame(&frame, js);
        true
    } else {
        false
    }
}

const IPC_EMIT_PREFIX: &str =
    "if(typeof window.__LUNAR_IPC_EMIT__==='function')window.__LUNAR_IPC_EMIT__(";

// Escape U+2028/U+2029 (JS line terminators serde leaves raw inside string
// literals): an embedded value can't terminate the statement.
pub(crate) fn escape_js_line_terminators(s: String) -> String {
    // Fast path: U+2028/U+2029 are vanishingly rare; avoid two full-string
    // scans + an allocation when neither is present (the normal case).
    if !s.contains(['\u{2028}', '\u{2029}']) {
        return s;
    }
    s.replace('\u{2028}', "\\u2028")
        .replace('\u{2029}', "\\u2029")
}

// JSON-encode as a JS string literal: a controlled value can't break out and inject.
pub(crate) fn js_string_literal(s: &str) -> String {
    escape_js_line_terminators(serde_json::to_string(s).unwrap_or_else(|_| "\"\"".to_string()))
}

/// `json` as a JS expression whose value is the one JSON describes. Spliced raw as an object
/// literal instead, a `"__proto__"` key would set the object's prototype, not make an own key.
pub(crate) fn js_json_expr(json: &str) -> String {
    format!("JSON.parse({})", js_string_literal(json))
}

/// The JS that hands `args`, JS expressions, to the page's listeners on `channel`.
pub(crate) fn js_emit_call(channel: &str, args: &[String]) -> String {
    // The channel only: the args may carry a plugin's data.
    crate::vprintln2!(
        "[IPC]    Rust -> JS {}",
        crate::ui::log_safe_channel(channel)
    );
    let mut js = format!("{IPC_EMIT_PREFIX}{}", js_string_literal(channel));
    for arg in args {
        js.push(',');
        js.push_str(arg);
    }
    js.push_str(");");
    js
}

/// The JS that hands `data` to the page's listeners on `channel`; `None` when it does not serialize.
pub(crate) fn js_emit_data(channel: &str, data: &impl serde::Serialize) -> Option<String> {
    let json = serde_json::to_string(data).ok()?;
    Some(js_emit_call(channel, &[js_json_expr(&json)]))
}

pub(crate) fn emit_ipc_event(channel: &str) {
    let _ = eval_js(&js_emit_call(channel, &[]));
}

pub(crate) fn emit_ipc_event_with_args(channel: &str, args: &[&str]) {
    let args_js: Vec<String> = args.iter().copied().map(js_string_literal).collect();
    let _ = eval_js(&js_emit_call(channel, &args_js));
}

pub(crate) fn emit_ipc_event_with_data(channel: &str, data: &impl serde::Serialize) {
    if let Some(js) = js_emit_data(channel, data) {
        let _ = eval_js(&js);
    }
}

#[cfg(test)]
#[path = "../../tests/unit/app_state/js.rs"]
mod tests;
