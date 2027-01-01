//! Telling this host which track a cast plays: its page and the OS media controls.

use cef::*;

/// Push track metadata to the local frontend when a Connect receiver loads a new track.
pub(super) fn emit_receiver_metadata(media: &crate::connect::types::MediaInfo) {
    // Update OS media controls (SMTC)
    let title = media
        .metadata
        .as_ref()
        .and_then(|m| m.title.as_deref())
        .unwrap_or("Unknown");
    let artist = media
        .metadata
        .as_ref()
        .and_then(|m| m.artists.as_ref())
        .and_then(|a| {
            if let Some(arr) = a.as_array() {
                arr.first().and_then(|v| v.as_str())
            } else {
                a.as_str()
            }
        })
        .unwrap_or("Unknown");
    let duration_ms = media
        .metadata
        .as_ref()
        .and_then(|m| m.duration)
        .unwrap_or(0);
    let duration_secs = if duration_ms > 0 {
        Some(duration_ms as f64 / 1000.0)
    } else {
        None
    };
    // OsMediaControls (SMTC) lives on CEF's UI thread. A receiver started at boot can load a track
    // before CEF is up, when a post only earns CEF's warning.
    if crate::app_state::context_ready() {
        let mut task = ReceiverMetadataTask::new(
            media.track_id(),
            title.to_string(),
            artist.to_string(),
            duration_secs,
        );
        post_task(ThreadId::UI, Some(&mut task));
    }

    // Emit full MediaInfo to frontend for player bar + Redux updates
    crate::connect::ipc::post_emit_with_data(
        "connect.receiver.media_changed",
        &media.page_payload(),
    );
}

wrap_task! {
    struct ReceiverMetadataTask {
        track_id: Option<String>,
        title: String,
        artist: String,
        duration_secs: Option<f64>,
    }
    impl Task {
        fn execute(&self) {
            crate::app_state::with_state(|state| {
                // Recorded together because the controller hands them over together. The
                // frontend echoes this track back as a `player.metadata` frame after a
                // network round trip; without the id, that frame could not tell the length
                // was measured for its own track. A frame with no length records nothing; an
                // art or title refresh says nothing about a duration already decoded, and
                // repeat-one re-announces the very track that is playing.
                if let Some(secs) = self.duration_secs {
                    state.record_measured_duration(crate::app_state::MeasuredDuration::new(
                        self.track_id.clone(),
                        secs,
                    ));
                }
                *crate::state::CURRENT_METADATA
                    .lock()
                    .unwrap_or_else(|e| e.into_inner()) = Some(crate::state::TrackMetadata {
                    title: self.title.clone(),
                    artist: self.artist.clone(),
                    quality: String::new(),
                    id: self.track_id.clone(),
                    ..Default::default()
                });
            });
            // Runs after the state write and outside its lock, like the page's own announcement.
            // Only title, artist and length are announced; the album and the cover are left out.
            crate::app_state::with_media_controls(|mc| {
                mc.set_metadata(&self.title, &self.artist, "", None, self.duration_secs);
            });
        }
    }
}
