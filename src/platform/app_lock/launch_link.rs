//! Reads the launch events of a second launch, for the link it was started for.
//! `open -n tidal://...` sends that link as a `'GURL'` Apple Event, which this process receives
//! by pumping its `NSApplication` events, and which is lost if left unread.

use std::cell::RefCell;
use std::time::{Duration, Instant};

use objc2::rc::Retained;
use objc2::runtime::{AnyObject, NSObject};
use objc2::{AnyThread, ClassType, DefinedClass, MainThreadMarker, define_class, msg_send, sel};
use objc2_app_kit::{
    NSApp, NSApplication, NSEvent, NSEventMask, NSEventModifierFlags, NSEventType,
};
use objc2_foundation::{NSAppleEventDescriptor, NSAppleEventManager, NSDate, NSPoint, NSString};

use super::stream_channel::{Drained, Late};

/// `'GURL'`, both the event class and the event id Launch Services sends for a link.
const GET_URL: u32 = u32::from_be_bytes(*b"GURL");
/// `'aevt'` and `'oapp'` announce a launch. A launch reads as no link until a `'GURL'` with a
/// readable link replaces that, and one with no link sends no `'GURL'`.
const CORE_EVENTS: u32 = u32::from_be_bytes(*b"aevt");
const OPEN_APP: u32 = u32::from_be_bytes(*b"oapp");
/// `'----'`, the keyword holding an Apple Event's direct parameter.
const DIRECT_OBJECT: u32 = u32::from_be_bytes(*b"----");

/// What the launch events have said: the first readable link, or no link.
#[derive(Clone)]
enum Seen {
    Link(String),
    NoLink,
}

/// What the handlers leave for `drain`. `unread` counts the `'GURL'` events this launch could not
/// take: one after a link was taken, or one with no readable string.
struct State {
    mtm: MainThreadMarker,
    seen: Option<Seen>,
    unread: usize,
}

define_class!(
    /// Exists only to own the selectors the event manager calls back on.
    #[unsafe(super(NSObject))]
    #[ivars = RefCell<State>]
    struct LaunchEventHandler;

    impl LaunchEventHandler {
        #[unsafe(method(handleGetURLEvent:withReplyEvent:))]
        fn handle_get_url(
            &self,
            event: &NSAppleEventDescriptor,
            _reply: &NSAppleEventDescriptor,
        ) {
            // SAFETY: the keyword is a FourCharCode and the receiver is the event descriptor
            // the manager passed in.
            let direct: Option<Retained<NSAppleEventDescriptor>> =
                unsafe { msg_send![event, paramDescriptorForKeyword: DIRECT_OBJECT] };
            let url = direct
                .and_then(|direct| direct.stringValue())
                .map(|url| url.to_string());
            let mut state = self.ivars().borrow_mut();
            match url {
                Some(url) if !matches!(state.seen, Some(Seen::Link(_))) => {
                    state.seen = Some(Seen::Link(url));
                }
                _ => state.unread += 1,
            }
            state.seen.get_or_insert(Seen::NoLink);
            let mtm = state.mtm;
            drop(state);
            wake_pump(mtm);
        }

        #[unsafe(method(handleOpenAppEvent:withReplyEvent:))]
        fn handle_open_app(
            &self,
            _event: &NSAppleEventDescriptor,
            _reply: &NSAppleEventDescriptor,
        ) {
            let mut state = self.ivars().borrow_mut();
            state.seen.get_or_insert(Seen::NoLink);
            let mtm = state.mtm;
            drop(state);
            wake_pump(mtm);
        }
    }
);

/// An Apple Event is not an `NSEvent`: the wait for the next `NSEvent` does not end once its
/// handler has run. This posts an empty `NSEvent` to end it, for `drain` to read what was seen.
fn wake_pump(mtm: MainThreadMarker) {
    // SAFETY: the selector, the argument types and the nullable result are those of
    // `+otherEventWithType:...`.
    let event: Option<Retained<NSEvent>> = unsafe {
        msg_send![
            NSEvent::class(),
            otherEventWithType: NSEventType::ApplicationDefined,
            location: NSPoint::new(0.0, 0.0),
            modifierFlags: NSEventModifierFlags::empty(),
            timestamp: 0.0f64,
            windowNumber: 0isize,
            context: None::<&AnyObject>,
            subtype: 0i16,
            data1: 0isize,
            data2: 0isize,
        ]
    };
    if let Some(event) = event {
        NSApp(mtm).postEvent_atStart(&event, true);
    }
}

/// One turn of the application's event loop: waits up to `wait` for an event and dispatches it.
/// An Apple Event reaches its handler inside this call.
/// Returns whether an `NSEvent` was dispatched.
fn pump(app: &NSApplication, mode: &NSString, wait: Duration) -> bool {
    let until = NSDate::dateWithTimeIntervalSinceNow(wait.as_secs_f64());
    let event = app.nextEventMatchingMask_untilDate_inMode_dequeue(
        NSEventMask::Any,
        Some(&until),
        mode,
        true,
    );
    event.inspect(|event| app.sendEvent(event)).is_some()
}

/// Pumps the application's events for up to `bound` and reports what the launch events said: a
/// link, no link, or nothing in time, with the count of links it could not take. Claims the
/// application singleton first, as `main` does before `initialize`.
pub(super) fn drain(bound: Duration) -> Late {
    let mtm = crate::platform::cef_app::install();
    let app = NSApp(mtm);
    let mode = NSString::from_str("kCFRunLoopDefaultMode");
    let began = Instant::now();

    let state = State {
        mtm,
        seen: None,
        unread: 0,
    };
    let handler = LaunchEventHandler::alloc().set_ivars(RefCell::new(state));
    // SAFETY: `init` on a freshly allocated instance of our own class.
    let handler: Retained<LaunchEventHandler> = unsafe { msg_send![super(handler), init] };
    let manager = NSAppleEventManager::sharedAppleEventManager();
    let target: &AnyObject = &handler;
    // SAFETY: each selector matches a method defined above, and the codes are the
    // FourCharCodes the typed binding would pass.
    unsafe {
        let _: () = msg_send![
            &*manager,
            setEventHandler: target,
            andSelector: sel!(handleGetURLEvent:withReplyEvent:),
            forEventClass: GET_URL,
            andEventID: GET_URL,
        ];
        let _: () = msg_send![
            &*manager,
            setEventHandler: target,
            andSelector: sel!(handleOpenAppEvent:withReplyEvent:),
            forEventClass: CORE_EVENTS,
            andEventID: OPEN_APP,
        ];
    }

    loop {
        let left = bound.saturating_sub(began.elapsed());
        if left.is_zero() || handler.ivars().borrow().seen.is_some() {
            break;
        }
        pump(&app, &mode, left);
    }
    // Zero-wait passes follow while events keep coming, within `bound`: a link behind `oapp` or
    // behind an unreadable one is taken, and a link behind a link is counted.
    while began.elapsed() < bound && pump(&app, &mode, Duration::ZERO) {}

    // SAFETY: both codes are FourCharCodes; the handler for this pair is the one set above.
    // It only records and delivers nothing: it is removed for `url_event::install` to register
    // its own on a free pair, with no reliance on what a second registration does.
    unsafe {
        let _: () = msg_send![
            &*manager,
            removeEventHandlerForEventClass: GET_URL,
            andEventID: GET_URL,
        ];
    }
    let (seen, unread) = {
        let state = handler.ivars().borrow();
        (state.seen.clone(), state.unread)
    };
    // The manager does not retain its handler, and the one for `oapp` stays registered: the handler
    // is leaked on purpose, like the one `url_event::install` builds.
    std::mem::forget(handler);

    crate::vprintln!(
        "[LOCK]   launch events read in {:?}: {}",
        began.elapsed(),
        match &seen {
            Some(Seen::Link(_)) => "a link",
            Some(Seen::NoLink) => "no link",
            None => "nothing",
        }
    );
    let read = match seen {
        Some(Seen::Link(url)) => Drained::Link(url),
        Some(Seen::NoLink) => Drained::NoLink,
        None => Drained::TimedOut,
    };
    Late { read, unread }
}
