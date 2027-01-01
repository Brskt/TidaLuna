//! Tests for `src/connect/receiver/queue/route.rs`, attached to it by `#[path]`.

use super::*;
use crate::connect::receiver::queue::tests::{casting, item};

const PICK: Option<ListenerAct> = Some(ListenerAct::Pick);
const AUTOMATIC: Option<ListenerAct> = None;

/// TIDAL's advance on the SDK's `ended` names a track the queue may hold, and its Next reloads
/// the cast's own: settled as playing, that reload's autoplay resumed a cast the phone had
/// paused. A step plays whatever track the page names, and a load not owned by Connect is refused.
#[test]
fn a_load_on_the_first_item_is_routed_by_its_act_and_owner() {
    let (queue, _notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 0);

    for (media_id, act, origin, expected) in [
        (
            "222",
            PICK,
            LoadOrigin::Connect,
            CastRoute::Select { index: 1 },
        ),
        ("999", PICK, LoadOrigin::Connect, CastRoute::RefusePick),
        ("222", AUTOMATIC, LoadOrigin::Connect, CastRoute::Refuse),
        ("111", NEXT, LoadOrigin::Connect, CastRoute::Next),
        ("999", NEXT, LoadOrigin::Connect, CastRoute::Next),
        ("111", PREVIOUS, LoadOrigin::Connect, CastRoute::Previous),
        ("111", NEXT, LoadOrigin::Local, CastRoute::Refuse),
        ("111", PREVIOUS, LoadOrigin::Local, CastRoute::Refuse),
    ] {
        assert_eq!(
            queue.cast_route(media_id, act, origin),
            expected,
            "{media_id}, {act:?}, {origin:?}"
        );
    }
}

/// TIDAL reloads its playing track on its own (a pick played past its length, a page reload's
/// restore): refusing it raised the "controlled via another client" banner. A pick of it is a
/// select, never a settle, and a load served after the cast ended has nothing to settle on.
#[test]
fn a_load_naming_the_track_the_cast_plays_is_routed_by_its_act_and_owner() {
    let (queue, _notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 1);

    for (act, origin, expected) in [
        (AUTOMATIC, LoadOrigin::Connect, CastRoute::Playing),
        (PICK, LoadOrigin::Connect, CastRoute::Select { index: 1 }),
        (PICK, LoadOrigin::Local, CastRoute::Refuse),
        (AUTOMATIC, LoadOrigin::Local, CastRoute::Refuse),
    ] {
        assert_eq!(
            queue.cast_route("222", act, origin),
            expected,
            "{act:?}, {origin:?}"
        );
    }
}

#[test]
fn a_load_while_the_window_is_not_loaded_is_refused() {
    // Without a loaded window the items go unread, even to settle on the track the cast plays.
    let (mut queue, _notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 1);
    queue.state = QueueState::Loading;

    assert_eq!(
        queue.cast_route("222", AUTOMATIC, LoadOrigin::Connect),
        CastRoute::Refuse
    );
}

#[test]
fn a_pick_while_the_window_is_not_loaded_is_refused_as_a_pick() {
    // Refused as any other load, it left the page's queue on the pick, which a Play after the cast
    // resumed: only the refusal of a pick announces the cast's track back to the page.
    let (mut queue, _notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 1);

    for state in [QueueState::Idle, QueueState::Loading] {
        queue.state = state;
        for media_id in ["222", "999"] {
            assert_eq!(
                queue.cast_route(media_id, PICK, LoadOrigin::Connect),
                CastRoute::RefusePick,
                "{state:?}, pick {media_id}"
            );
        }
    }
}

#[test]
fn a_track_queued_twice_resolves_to_the_copy_the_controller_reaches_next() {
    // The earlier copy is one the controller has already played past.
    let (queue, _notifies) = casting(
        vec![item("i-1", "111"), item("i-2", "222"), item("i-3", "111")],
        1,
    );

    assert_eq!(
        queue.cast_route("111", PICK, LoadOrigin::Connect),
        CastRoute::Select { index: 2 }
    );
}

const NEXT: Option<ListenerAct> = Some(ListenerAct::Next);
const PREVIOUS: Option<ListenerAct> = Some(ListenerAct::Previous);

#[test]
fn a_listeners_step_reaches_the_queue_whatever_state_its_window_is_in() {
    // Refused by `cast_route`, the listener's step never reached `step`.
    let (mut queue, _notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 0);

    for state in [QueueState::Idle, QueueState::Loading] {
        queue.state = state;
        assert_eq!(
            queue.cast_route("111", NEXT, LoadOrigin::Connect),
            CastRoute::Next,
            "{state:?}"
        );
        assert_eq!(
            queue.cast_route("111", PREVIOUS, LoadOrigin::Connect),
            CastRoute::Previous,
            "{state:?}"
        );
    }
}
