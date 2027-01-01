//! Tests for `src/connect/receiver/queue/play.rs`, attached to it by `#[path]`.

use super::*;
use crate::connect::receiver::outbox::Outbox;
use crate::connect::receiver::queue::ConnectHttp;
use crate::connect::types::MediaInfo;

/// A command sent while the track waits on a token is answered as done: the replay that the token
/// brings must open by it.
#[tokio::test]
async fn a_kept_track_opens_by_the_phones_last_command() {
    use crate::connect::receiver::outbox::Effect;
    use crate::connect::receiver::playback::PlaybackController;
    use crate::connect::receiver::speaker_bridge::SpeakerBridge;
    let named: NamedMedia =
        serde_json::from_value(serde_json::json!({ "itemId": "i-1", "mediaId": "111" })).unwrap();
    // Read by the seek alone.
    let payload = serde_json::json!({ "position": 90 });
    let at = |position_ms, play| Opening { position_ms, play };
    for (kept, command, expected) in [
        (at(30, false), "play", at(30, true)),
        (at(30, true), "pause", at(30, false)),
        (at(30, false), "seek", at(90, false)),
    ] {
        let outbox = Outbox::default();
        let mut queue = QueueManager::new(ConnectHttp::production(), outbox.clone());
        let mut playback = PlaybackController::new(SpeakerBridge::new(), outbox.clone());
        let expired = Resolution::TokenExpired {
            media: MediaInfo::from(named.clone()),
            body: String::new(),
        };
        queue.announce(named.clone(), kept, expired);
        crate::connect::receiver::routing::dispatch_playback(
            &mut playback,
            &mut queue,
            command,
            &payload,
        );
        outbox.take();

        // Plain http: the replay is refused before any network.
        let info =
            serde_json::json!({ "contentServerInfo": { "serverUrl": "http://api.tidal.com/v1" } });
        queue
            .handle_command(1, None, "updateServerInfo", &info)
            .await;
        let opened = outbox.take().into_iter().find_map(|effect| match effect {
            Effect::Queue(event) => match *event {
                QueueNotifyEvent::SetMedia { opening, .. } => Some(opening),
                _ => None,
            },
            _ => None,
        });
        assert_eq!(opened, Some(expected), "{command}");
    }
}
