//! Tests for `src/connect/mdns/peer_name.rs`, attached to it by `#[path]`.

use super::*;

/// The name comes from the network and ends up on the page.
#[test]
fn a_name_from_the_network_cannot_hide_reorder_or_flood_what_is_shown() {
    let long = "x".repeat(NAME_MAX * 4);
    for (raw, shown) in [
        ("  iPad \u{202E}daPi\u{0007}\n", Some("iPad daPi")),
        ("\u{200D} \u{200C}", None),
        (long.as_str(), Some(&long[..NAME_MAX])),
    ] {
        assert_eq!(readable(raw).as_deref(), shown, "{raw:?}");
    }
}
