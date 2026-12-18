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

fn stored_with(refused: Option<&str>) -> StoredPlugin {
    StoredPlugin {
        name: "Foo".into(),
        manifest: "{}".into(),
        code: "code".into(),
        content_hash: content_hash("code"),
        refused: refused.map(str::to_string),
    }
}

/// A new manifest alone is a new version (its dependencies), and only the exact bytes that failed
/// are known bad: the next build of the source is a version like any other.
#[test]
fn only_the_version_that_failed_is_known_bad() {
    let bad = version_token(r#"{"v":1}"#, &content_hash("code1"));
    let stored = stored_with(Some(&bad));
    let cases = [
        ("{}", "code", Verdict::Same),
        (r#"{"v":2}"#, "code", Verdict::Differs),
        (r#"{"v":1}"#, "code1", Verdict::KnownBad),
        (r#"{"v":1}"#, "code2", Verdict::Differs),
    ];
    for (manifest, code, verdict) in cases {
        let token = version_token(manifest, &content_hash(code));
        assert_eq!(
            Verdict::of(&stored, manifest, code, &token),
            verdict,
            "{manifest} {code}"
        );
    }
}

/// A launch never pulls a version that failed again: it would fail and leave the plugin stopped at
/// every start. The user's own Reload or Update still may.
#[test]
fn only_a_launch_leaves_a_known_bad_version() {
    use Verdict::*;
    let cases = [
        (Pull::Automatic, Same, Step::UpToDate),
        (Pull::Automatic, Differs, Step::Store),
        (Pull::Automatic, KnownBad, Step::Skip),
        (Pull::Requested, Same, Step::UpToDate),
        (Pull::Requested, Differs, Step::Store),
        (Pull::Requested, KnownBad, Step::Store),
    ];
    for (asker, verdict, step) in cases {
        assert_eq!(asker.step(verdict), step, "{asker:?} {verdict:?}");
    }
}
