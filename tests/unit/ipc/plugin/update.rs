//! Tests for `src/ipc/plugin/update.rs`, attached to it by `#[path]`.

use super::*;

/// A restart whose new code failed is shown off only once its flag is off on disk: a card shown
/// off over an enabled row stays wrong until the next launch.
#[test]
fn a_failed_restart_is_shown_off_only_once_its_flag_is_written_off() {
    assert!(matches!(
        failed_restart("x".to_string(), true),
        Restarted::Disabled(why) if why == "x"
    ));
    assert!(matches!(
        failed_restart("x".to_string(), false),
        Restarted::Stopped(why) if why.contains("could not be turned off")
    ));
}

/// A `.json` missing for a moment must not replace a real manifest (its dependencies, its type)
/// with the one made up for a plugin that never had one; a real `.json` replaces it whatever
/// keys it keeps.
#[test]
fn only_a_made_up_manifest_is_kept_from_a_real_one() {
    let real = r#"{"name":"p","main":"p.mjs","luna":{"type":"library"}}"#;
    let made_up = r#"{"main":"https://a/p.mjs","name":"p"}"#;
    let cases = [
        (Manifest::MadeUp(made_up.to_string()), real, false),
        (Manifest::MadeUp(made_up.to_string()), made_up, true),
        (
            Manifest::Served(r#"{"name":"p","main":"p.mjs"}"#.to_string()),
            real,
            true,
        ),
    ];
    for (fetched, stored, replaces) in cases {
        assert_eq!(fetched.replaces(stored), replaces, "{stored}");
    }
}
