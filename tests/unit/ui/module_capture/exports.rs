//! Tests for `src/ui/module_capture/exports.rs`, attached to it by `#[path]`.

use super::append_capture;

#[test]
fn captures_named_specifiers() {
    for (src, expected) in [
        (
            "var a=1,b=2;export{a as createElement,b as useState};",
            &[
                "export{a as createElement,b as useState}",
                "createElement: a",
                "useState: b",
            ][..],
        ),
        // `export{X as default}` is a named specifier like the others.
        ("var X={};export{X as default};", &["default: X"]),
        // TIDAL's react chunk tail: minified named exports of CJS loader fns. Every binding is
        // captured for modules.ts to call the right one.
        (
            "var f=1,c=2,m=3;export{f as a,c as i,m as t};",
            &["a: f", "i: c", "t: m"],
        ),
    ] {
        let out = append_capture(src, &["react"]);
        assert!(
            out.contains(r#"globalThis.__LUNA_CAP&&globalThis.__LUNA_CAP("react",{"#),
            "{src}"
        );
        for part in expected {
            assert!(out.contains(part), "{src}: {part}");
        }
    }
}

/// The parser recovers from a `const` with no initializer and still yields the export; only its
/// diagnostics keep a chunk TIDAL ships broken from being captured half-read.
#[test]
fn a_chunk_the_parser_recovers_from_with_diagnostics_is_left_unchanged() {
    let src = "export const a=1;const b;";
    assert_eq!(append_capture(src, &["react"]), src);
}
