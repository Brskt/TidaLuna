//! Tests for `src/player/thread/load/awaited.rs`, attached to it by `#[path]`.

use super::settle_load;

/// A stale settle must not clear a newer in-flight load. A load that failed delivered no
/// `handle_load`; the play deferred on its generation must not dangle either.
#[test]
fn a_settle_clears_only_what_waits_on_its_own_generation() {
    for (loading_gen, pending_play, generation, expected) in [
        (Some(6), None, 5, (Some(6), None)),
        (Some(5), Some(5), 5, (None, None)),
        (None, Some(9), 5, (None, Some(9))),
    ] {
        assert_eq!(
            settle_load(loading_gen, pending_play, generation),
            expected,
            "settle_load({loading_gen:?}, {pending_play:?}, {generation})"
        );
    }
}
