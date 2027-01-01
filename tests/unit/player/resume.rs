//! Tests for `src/player/resume.rs`, attached to it by `#[path]`.

use super::*;

/// The third load of one launch and of the next share an id. Kept, the position of the first track
/// opens the second in the middle.
#[test]
fn the_position_of_a_dash_track_is_not_known_to_the_next_launch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("resume_position.json");
    let dash = crate::player::track_identity::dash_track_id(3);
    for (id, kept) in [(&*dash, None), ("https://cdn/track.flac", Some(100.0))] {
        let mut store = ResumeStore::new(path.clone());
        store.set(id, 100.0);
        store.flush_if_due(true);
        assert_eq!(ResumeStore::new(path.clone()).get(id), kept, "{id}");
    }
}
