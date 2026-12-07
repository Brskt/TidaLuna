//! Tests for `src/util/device_name.rs`, attached to it by `#[path]`.

use super::*;

#[test]
fn a_device_name_is_recognised_as_windows_10_resolves_it() {
    for name in [
        "CON",
        "con",
        "Nul.flac",
        "PRN.x.y",
        "aux",
        "CONIN$.flac",
        "conout$",
        "COM1",
        "lpt9.m4a",
        "COM\u{b9}.flac",
        "LPT\u{b3}",
        "COM\u{b2}",
        "CON .flac",
        "NUL   .flac",
        "CON:x",
        "CON.",
    ] {
        assert!(is_dos_device(name), "{name:?}");
    }
}

/// The name comes from a plugin: a multibyte character before byte 3 must not panic.
#[test]
fn a_multibyte_character_near_the_prefix_is_not_a_device() {
    assert!(!is_dos_device("CO\u{e9}"));
}
