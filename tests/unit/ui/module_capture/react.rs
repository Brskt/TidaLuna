//! Tests for `src/ui/module_capture/react.rs`, attached to it by `#[path]`.

use super::tag_create_root;

#[test]
fn tags_the_create_root_assignment() {
    // The shape of the module that assigns createRoot: one assignment onto a CJS exports
    // object, every other mention of the name being a call.
    let src =
        "var ek=t();e.createRoot=function(e,t){return 1};window.__reactRoot??=ek.createRoot(Z9);";
    let out = tag_create_root(src);
    assert!(out.contains("e.createRoot=globalThis.__lunaCreateRoot=function(e,t){"));
    // Exactly one tag lands: the calls are left alone.
    assert_eq!(out.matches("__lunaCreateRoot").count(), 1);
    assert!(out.contains("ek.createRoot(Z9)"));
}

#[test]
fn tag_skips_calls_comparisons_and_longer_names() {
    for src in [
        "ek.createRoot(container);",
        "if(m.createRoot==null){}",
        "if(m.createRoot===f){}",
        "x.createRootContainer=1;",
        "console.log(1);",
    ] {
        assert_eq!(tag_create_root(src), src, "must not tag: {src}");
    }
}
