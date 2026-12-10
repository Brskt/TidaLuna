//! The user's last real input, which a page's launch outside the app spends: no page script (a
//! plugin's included) opens anything the user did not just ask for. Chromium applies this rule
//! only to the popups it opens, and we cancel them all.

use std::sync::Mutex;
use std::time::{Duration, Instant};

use cef::sys::{cef_dom_key_t, cef_event_flags_t};
use cef::{GestureInputEventType, KeyEventType, MouseInputEventType};

/// How long an input allows one launch, the same as Blink's transient activation
/// (`kActivationLifespan`).
pub(crate) const WINDOW: Duration = Duration::from_secs(5);

/// The last real input not yet spent. Fed by the browser's input handler, which a page's
/// synthetic events never reach.
pub(crate) struct Activation(Mutex<Option<Instant>>);

/// One launch an input allows. Only [`Activation::take`] makes one.
pub(crate) struct Ticket(());

pub(crate) static ACTIVATION: Activation = Activation::new();

impl Activation {
    pub(crate) const fn new() -> Self {
        Self(Mutex::new(None))
    }

    pub(crate) fn stamp(&self, now: Instant) {
        *self.0.lock().unwrap_or_else(|e| e.into_inner()) = Some(now);
    }

    /// Spends the input stamped within [`WINDOW`] of `now` and returns its ticket, or `None`.
    pub(crate) fn take(&self, now: Instant) -> Option<Ticket> {
        let mut last = self.0.lock().unwrap_or_else(|e| e.into_inner());
        let at = (*last)?;
        if now.saturating_duration_since(at) > WINDOW {
            return None;
        }
        *last = None;
        Some(Ticket(()))
    }

    /// Like `take`, but only for a popup CEF flagged as user-initiated; otherwise nothing is spent.
    pub(crate) fn take_for_popup(&self, user_gesture: bool, now: Instant) -> Option<Ticket> {
        if !user_gesture {
            return None;
        }
        self.take(now)
    }
}

const NOT_AN_ACTIVATION: [cef_dom_key_t; 17] = [
    cef_dom_key_t::CEF_DOM_KEY_ESCAPE,
    cef_dom_key_t::CEF_DOM_KEY_ACCEL,
    cef_dom_key_t::CEF_DOM_KEY_ALT,
    cef_dom_key_t::CEF_DOM_KEY_ALT_GRAPH,
    cef_dom_key_t::CEF_DOM_KEY_CAPS_LOCK,
    cef_dom_key_t::CEF_DOM_KEY_CONTROL,
    cef_dom_key_t::CEF_DOM_KEY_FN,
    cef_dom_key_t::CEF_DOM_KEY_FN_LOCK,
    cef_dom_key_t::CEF_DOM_KEY_HYPER,
    cef_dom_key_t::CEF_DOM_KEY_META,
    cef_dom_key_t::CEF_DOM_KEY_NUM_LOCK,
    cef_dom_key_t::CEF_DOM_KEY_SCROLL_LOCK,
    cef_dom_key_t::CEF_DOM_KEY_SHIFT,
    cef_dom_key_t::CEF_DOM_KEY_SHIFT_LEVEL5,
    cef_dom_key_t::CEF_DOM_KEY_SUPER,
    cef_dom_key_t::CEF_DOM_KEY_SYMBOL,
    cef_dom_key_t::CEF_DOM_KEY_SYMBOL_LOCK,
];

/// The flag marking a held key's repeat, widened to `i64`: CEF's flag type is signed or unsigned
/// by platform.
const IS_REPEAT: i64 = cef_event_flags_t::CEF_EVENTFLAG_IS_REPEAT.0 as i64;

/// A press of any button, as Blink counts one.
pub(crate) fn mouse_activates(kind: MouseInputEventType) -> bool {
    kind == MouseInputEventType::DOWN
}

/// A tap, as Blink counts one: not the finger going down, which may start a scroll.
pub(crate) fn gesture_activates(kind: GestureInputEventType) -> bool {
    kind == GestureInputEventType::TAP
}

/// A key press that is neither a modifier nor Escape, as Blink counts one. Repeats are excluded:
/// holding a key would rearm the window for good.
pub(crate) fn key_activates(kind: KeyEventType, dom_key: u32, modifiers: u32) -> bool {
    let pressed = kind == KeyEventType::RAWKEYDOWN || kind == KeyEventType::KEYDOWN;
    let repeat = i64::from(modifiers) & IS_REPEAT != 0;
    pressed && !repeat && !NOT_AN_ACTIVATION.iter().any(|key| *key as u32 == dom_key)
}

#[cfg(test)]
#[path = "../../tests/unit/ui/activation.rs"]
mod tests;
