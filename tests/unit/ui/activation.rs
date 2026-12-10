//! Tests for `src/ui/activation.rs`, attached to it by `#[path]`.

use super::*;

/// A plugin looping on one click gets one tab.
#[test]
fn an_input_allows_one_launch_within_its_window() {
    let t0 = Instant::now();
    let activation = Activation::new();
    assert!(activation.take(t0).is_none(), "no input yet");

    activation.stamp(t0);
    assert!(activation.take(t0 + WINDOW).is_some());
    assert!(activation.take(t0 + WINDOW).is_none(), "the input is spent");

    activation.stamp(t0);
    assert!(
        activation
            .take(t0 + WINDOW + Duration::from_millis(1))
            .is_none(),
        "the input is too old"
    );
}

/// A popup opened without a gesture spends no input: it stays for the launch the user made.
#[test]
fn a_popup_without_a_gesture_spends_no_input() {
    let t0 = Instant::now();
    let activation = Activation::new();
    activation.stamp(t0);

    assert!(activation.take_for_popup(false, t0).is_none());

    assert!(activation.take_for_popup(true, t0).is_some());
}

/// A release, a modifier, Escape or a held key's repeat is no input: holding a key cannot keep a
/// plugin's launches coming.
#[test]
fn only_a_key_the_user_pressed_is_an_input() {
    let none = 0;
    let repeat = u32::try_from(i64::from(cef_event_flags_t::CEF_EVENTFLAG_IS_REPEAT.0)).unwrap();
    let letter = 'a' as u32 | cef_dom_key_t::CEF_DOM_KEY_UNICODE_FLAG as u32;
    let enter = cef_dom_key_t::CEF_DOM_KEY_ENTER as u32;
    let down = KeyEventType::KEYDOWN;

    assert!(key_activates(down, letter, none));
    assert!(key_activates(KeyEventType::RAWKEYDOWN, letter, none));
    assert!(key_activates(down, enter, none));
    assert!(!key_activates(KeyEventType::KEYUP, letter, none));
    assert!(!key_activates(KeyEventType::CHAR, letter, none));
    assert!(!key_activates(down, letter, repeat));
    for key in [
        cef_dom_key_t::CEF_DOM_KEY_ESCAPE,
        cef_dom_key_t::CEF_DOM_KEY_SHIFT,
        cef_dom_key_t::CEF_DOM_KEY_CONTROL,
    ] {
        assert!(!key_activates(down, key as u32, none), "{key:?}");
    }
}

/// A pointer move or release is no input; otherwise every hover would grant a launch to any script
/// listening for it.
#[test]
fn only_a_press_or_a_tap_is_an_input() {
    assert!(mouse_activates(MouseInputEventType::DOWN));
    assert!(!mouse_activates(MouseInputEventType::MOVE));
    assert!(!mouse_activates(MouseInputEventType::UP));

    assert!(gesture_activates(GestureInputEventType::TAP));
    assert!(!gesture_activates(GestureInputEventType::TAP_DOWN));
}
