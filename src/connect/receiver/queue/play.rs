//! Handing a track to the playback, and the one that a 401 keeps for the phone's next token.

use std::sync::atomic::{AtomicU32, Ordering};

use super::media::{Resolution, resolve_media_url};
use super::{QueueManager, QueueNotifyEvent};
use crate::connect::types::{HttpFailure, NamedMedia, Opening, QueueNotification};

impl QueueManager {
    /// Every track this receiver plays goes through here: resolved, then announced.
    pub(super) async fn play(&mut self, named: NamedMedia, opening: Opening) {
        let resolution = resolve_media_url(&self.http, self.content_server.as_ref(), &named).await;
        self.announce(named, opening, resolution);
    }

    /// Loads the last track again at `position_ms`, its url resolved anew.
    pub async fn replay(&mut self, position_ms: u64) {
        let Some(named) = self.played.clone() else {
            return;
        };
        let duration = named.metadata.as_ref().and_then(|m| m.duration);
        let opening = Opening::of_cast(Some(position_ms), Some(true), duration);
        self.play(named, opening).await;
    }

    /// Hands the playback a resolved track, or a refused one for it to fail. A 401 also tells
    /// the session's phones, which renew the token, and keeps the track for that token. Any
    /// newer track supplants the one kept. Any other refusal TIDAL answered goes to the phones too.
    fn announce(&mut self, named: NamedMedia, opening: Opening, resolution: Resolution) {
        self.pending_media = None;
        self.played = Some(named.clone());
        let (media_info, source) =
            match resolution {
                Resolution::Resolved {
                    media,
                    source,
                    device,
                } => {
                    if let Some(device) = device {
                        self.outbox.push(QueueNotifyEvent::DeviceKnown { device });
                    }
                    (media, Some(source))
                }
                Resolution::Refused { media, by_server } => {
                    if let Some(refusal) = by_server {
                        self.outbox.push(QueueNotifyEvent::ToSession(
                            Self::content_server_refusal(refusal.status, &refusal.body),
                        ));
                    }
                    (media, None)
                }
                Resolution::TokenExpired { media, body } => {
                    self.outbox
                        .push(QueueNotifyEvent::ToSession(Self::content_server_refusal(
                            401, &body,
                        )));
                    self.pending_media = Some((named, opening));
                    (media, None)
                }
            };
        self.outbox.push(QueueNotifyEvent::SetMedia {
            media_info,
            source,
            media_seq_no: next_media_seq(),
            opening,
        });
    }

    /// A stop or an ended session drops the track a 401 kept: a late token must not bring it
    /// back.
    pub fn cancel_pending_media(&mut self) {
        self.pending_media = None;
    }

    /// The controller's play or pause, for the track a 401 kept.
    pub fn play_pending_media(&mut self, play: bool) {
        if let Some((_, opening)) = &mut self.pending_media {
            opening.play = play;
        }
    }

    /// The controller's seek, for the track a 401 kept: past its end, it opens at the start.
    pub fn seek_pending_media(&mut self, position_ms: u64) {
        if let Some((named, opening)) = &mut self.pending_media {
            let duration = named.metadata.as_ref().and_then(|m| m.duration);
            *opening = Opening::of_cast(Some(position_ms), Some(opening.play), duration);
        }
    }

    fn content_server_refusal(status: u16, body: &str) -> serde_json::Value {
        let notification =
            QueueNotification::NotifyContentServerError(HttpFailure::new(status, body));
        serde_json::to_value(&notification).unwrap_or_default()
    }
}

fn next_media_seq() -> u32 {
    static SEQ: AtomicU32 = AtomicU32::new(0);
    SEQ.fetch_add(1, Ordering::Relaxed)
}

#[cfg(test)]
#[path = "../../../../tests/unit/connect/receiver/queue/play.rs"]
mod tests;
