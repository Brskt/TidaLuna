use crate::ui::activation::{ACTIVATION, gesture_activates, key_activates, mouse_activates};
use cef::*;

// Stamps each activating input before the page sees it, for a handler that opens something to
// find the stamp. A page's synthetic events stay in the renderer and never arrive here, and
// nothing is consumed.
wrap_input_handler! {
    pub(super) struct TidalInputHandler {
        _p: u8,
    }
    impl InputHandler {
        fn on_pre_mouse_event(
            &self,
            _browser: Option<&mut Browser>,
            event: Option<&MouseInputEvent>,
        ) -> ::std::os::raw::c_int {
            if event.is_some_and(|event| mouse_activates(event.type_)) {
                ACTIVATION.stamp(std::time::Instant::now());
            }
            0
        }
        fn on_pre_keyboard_event(
            &self,
            _browser: Option<&mut Browser>,
            event: Option<&KeyboardInputEvent>,
            _context: Option<&InputEventContext>,
            _is_keyboard_shortcut: Option<&mut ::std::os::raw::c_int>,
        ) -> ::std::os::raw::c_int {
            if event
                .is_some_and(|event| key_activates(event.type_, event.dom_key, event.modifiers))
            {
                ACTIVATION.stamp(std::time::Instant::now());
            }
            0
        }
        fn on_pre_gesture_event(
            &self,
            _browser: Option<&mut Browser>,
            event: Option<&GestureInputEvent>,
        ) -> ::std::os::raw::c_int {
            if event.is_some_and(|event| gesture_activates(event.type_)) {
                ACTIVATION.stamp(std::time::Instant::now());
            }
            0
        }
    }
}
