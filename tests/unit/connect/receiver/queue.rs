//! Tests for `src/connect/receiver/queue/mod.rs`, attached to it by `#[path]`.

use super::*;

pub(super) fn item(item_id: &str, media_id: &str) -> QueueItem {
    serde_json::from_value(serde_json::json!({
        "item_id": item_id,
        "media_id": media_id,
    }))
    .expect("two ids make a window item")
}

/// A receiver playing `items[idx]`, with the outbox of its effects in the test's hand.
fn playing(items: Vec<QueueItem>, idx: usize) -> (QueueManager, Outbox) {
    let outbox = Outbox::default();
    let mut queue = QueueManager::new(ConnectHttp::production(), outbox.clone());
    queue.queue_items = items;
    queue.current_index = Some(idx);
    (queue, outbox)
}

/// A receiver whose window is loaded, playing `items[idx]` for a controller.
pub(super) fn casting(items: Vec<QueueItem>, idx: usize) -> (QueueManager, Outbox) {
    let (mut queue, notifies) = playing(items, idx);
    queue.state = QueueState::Loaded;
    (queue, notifies)
}

#[tokio::test]
async fn commands_on_the_queue_are_refused_with_no_queue_loaded() {
    // TIDAL's receiver answers each of these 1002 in its IDLE state, and acts on none.
    let commands = [
        ("next", serde_json::json!({})),
        ("previous", serde_json::json!({})),
        (
            "selectQueueItem",
            serde_json::json!({ "mediaInfo": { "itemId": "i-2", "mediaId": "222" } }),
        ),
        ("setRepeatMode", serde_json::json!({ "repeatMode": "ALL" })),
        ("setShuffle", serde_json::json!({ "shuffle": true })),
    ];
    for state in [QueueState::Idle, QueueState::Loading] {
        for (command, payload) in &commands {
            let (mut queue, notifies) = casting(vec![item("i-1", "111"), item("i-2", "222")], 0);
            queue.state = state;

            assert_eq!(
                queue.handle_command(1, Some(1), command, payload).await,
                Some(RequestResult::NoQueue),
                "{state:?}: {command}"
            );
            assert!(
                notifies.take().is_empty(),
                "{state:?}: a refused {command} acted anyway"
            );
            assert_eq!(queue.state, state, "{command}");
        }
    }
}

#[test]
fn a_repeat_mode_reads_in_the_queue_servers_lowercase() {
    let words = serde_json::json!(["off", "one", "all"]);
    let modes: Vec<RepeatMode> = serde_json::from_value(words).unwrap();
    assert_eq!(modes, [RepeatMode::Off, RepeatMode::One, RepeatMode::All]);
}
