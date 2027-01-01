//! Tests for `src/connect/receiver/routing.rs`, attached to it by `#[path]`.

use super::*;

fn cast_load(load_id: u64) -> crate::player::ipc::CastLoad {
    crate::player::ipc::CastLoad {
        product_id: "120002099".to_string(),
        load_id,
        act: None,
    }
}

/// A load the loop took but never served went unanswered when the receiver stopped: the SDK
/// waits on every load with no timeout, and the page stayed stuck without a word.
#[tokio::test]
async fn a_load_left_in_the_channel_is_owed_its_answer_when_the_receiver_stops() {
    let _serialised = crate::connect::bridge::tests::BRIDGE_TESTS.lock().await;
    let (tx, mut rx) = crate::connect::bridge::channel();
    crate::connect::bridge::set_active(Some(tx));
    assert!(crate::connect::bridge::route_load(cast_load(41)));
    assert!(crate::connect::bridge::route_load(cast_load(42)));

    let owed = unserved_loads(&mut rx.events);
    let taken_after = crate::connect::bridge::route_load(cast_load(43));
    crate::connect::bridge::set_active(None);

    assert_eq!(owed, [41, 42]);
    assert!(
        !taken_after,
        "a load taken after the drain would never be answered"
    );
}
