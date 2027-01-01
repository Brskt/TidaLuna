//! The player SDK's network handler and Shaka's MediaSource test, both switched off.

use super::cursor::{Cursor, is_ident_byte};

/// The head of the one `enable` in TIDAL's chunks that sets a private flag: the SDK's
/// `ConnectionHandler`.
const SDK_ENABLE: &str = "static enable(){this.#";

/// Empties that `enable`. Listening, the SDK reloads a track that is not playing when the browser
/// comes back online: the reload ends the play session first, which on the last entry of the queue
/// pauses or starts the autoplay mix, and never plays the new one.
pub(super) fn disarm_sdk_reload(js: &str) -> String {
    let Some(start) = js.find(SDK_ENABLE) else {
        return js.to_string();
    };
    let mut c = Cursor {
        js,
        at: start + SDK_ENABLE.len(),
    };
    let matched = (|| {
        c.ident()?;
        c.lit("||=(this.#")?;
        let online = c.ident()?;
        c.lit("=()=>this.#")?;
        c.ident()?;
        c.lit("(),this.#")?;
        let offline = c.ident()?;
        c.lit("=()=>this.#")?;
        c.ident()?;
        c.lit("(),window.addEventListener(")?;
        c.quoted("offline")?;
        c.lit(",this.#")?;
        c.same(offline)?;
        c.lit(",!1),window.addEventListener(")?;
        c.quoted("online")?;
        c.lit(",this.#")?;
        c.same(online)?;
        c.lit(",!1),!0)}")
    })();
    match matched {
        Some(()) => format!("{}static enable(){{}}{}", &js[..start], &js[c.at..]),
        None => js.to_string(),
    }
}

/// Shaka stays in `src=` mode even once the clips install a MediaSource, keeping audio on our
/// `src` setter. Every gate keeps its head and loses its body, valid wherever a function stands;
/// `globalThis.__lunaShakaBlind`, set at the chunk's end, says the rewrite ran. Unchanged on no match.
pub(super) fn blind_shaka(js: &str) -> String {
    let mut out = String::new();
    let mut copied = 0;
    let mut from = 0;
    while let Some(rel) = js[from..].find("function") {
        let start = from + rel;
        from = start + "function".len();
        // The tail of a longer identifier, a method named `xfunction` for one, is no gate.
        if start > 0 && is_ident_byte(js.as_bytes()[start - 1]) {
            continue;
        }
        let mut c = Cursor { js, at: from };
        let Some(body) = (|| {
            // A gate in expression position may go unnamed.
            if c.lit(" ").is_some() {
                c.ident()?;
            }
            c.lit("(){")?;
            let body = c.at;
            c.lit("var ")?;
            let t = c.ident()?;
            c.lit("=")?;
            let g = c.ident()?;
            c.lit(".ManagedMediaSource||")?;
            c.same(g)?;
            c.lit(".MediaSource;return!!(")?;
            c.same(t)?;
            c.lit("&&")?;
            c.same(t)?;
            c.lit(".isTypeSupported)}")?;
            Some(body)
        })() else {
            continue;
        };
        out.push_str(&js[copied..body]);
        out.push_str("return!1}");
        copied = c.at;
        from = c.at;
    }
    if copied == 0 {
        return js.to_string();
    }
    out.push_str(&js[copied..]);
    out.push_str("\n;globalThis.__lunaShakaBlind=!0;");
    out
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture/player.rs"]
mod tests;
