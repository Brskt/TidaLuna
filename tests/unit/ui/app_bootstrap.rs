//! Tests for `src/ui/app_bootstrap.rs`, attached to it by `#[path]`.

use super::*;

/// What CEF already wrote into the switch stays, each entry once, and ours comes first: Chromium
/// keeps the first entry of a name.
#[test]
fn our_features_join_the_list_cef_already_wrote() {
    for (ours, existing, expected) in [
        (&["A", "B"][..], "", "A,B"),
        (
            &["A"][..],
            "GlicActorUi,LensOverlay",
            "A,GlicActorUi,LensOverlay",
        ),
        (&["A", "B"][..], "B,C", "A,B,C"),
        (&["A", "A"][..], "", "A"),
        (&["A"][..], " C ,, D,", "A,C,D"),
        (&["A"][..], "*A", "A,*A"),
    ] {
        assert_eq!(
            merged_feature_list(ours, existing),
            expected,
            "{ours:?} + {existing:?}"
        );
    }
}
