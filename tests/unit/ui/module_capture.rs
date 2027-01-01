//! Tests for `src/ui/module_capture/mod.rs`, attached to it by `#[path]`.

use super::fixture::VOLUME_RESTORE;
use super::*;

#[test]
fn every_tidal_chunk_reaches_the_filter_and_nothing_else_does() {
    // The name says nothing about what a chunk holds: TIDAL regroups them between builds.
    let u = |s: &str| RequestUrl::new(s.to_string());
    for url in [
        "https://desktop.tidal.com/assets/framework-5UZfIiSp.js",
        "https://desktop.tidal.com/assets/react-Cif6l2Tn.js",
        "https://desktop.tidal.com/assets/polyfills-6IYD1ggq.js",
    ] {
        assert!(is_tidal_chunk(&u(url)), "{url}");
    }
    for url in [
        "https://resources.tidal.com/assets/framework-x.js",
        "https://desktop.tidal.com/assets/index-x.css",
        "https://desktop.tidal.com/framework-x.js",
    ] {
        assert!(!is_tidal_chunk(&u(url)), "{url}");
    }
}

// TIDAL's `framework-*` chunk in miniature: React, jsx-runtime, react-dom and react-dom/client
// behind the bundler's lazy CJS loaders under minified names, plus redux-saga's PUT runner.
const FRAMEWORK_CHUNK: &str = "var n=(e,t)=>()=>(t||(e((t={exports:{}}).exports,t),e=null),t.exports);\
var r=n((e=>{e.useState=function(){},e.createElement=function(){}})),\
m=n((e=>{e.jsx=function(){},e.jsxs=function(){}})),\
p=n((e=>{e.createPortal=function(e,t){return 1}})),\
y=n((e=>{e.createRoot=function(e,t){return 1}}));\
function Np(e,t,n){var r=t.channel,i=t.action;try{t=(r?r.put:e.dispatch)(i)}catch(e){}}\
export{r as _t,m as mt,p as pt,y as ft};";

#[test]
fn one_chunk_gets_every_rewrite_its_content_calls_for() {
    assert_eq!(
        chunk_rewrites(FRAMEWORK_CHUNK),
        [
            ChunkRewrite::TapSagaPut,
            ChunkRewrite::TagCreateRoot,
            ChunkRewrite::Capture("react"),
            ChunkRewrite::Capture("react/jsx-runtime"),
            ChunkRewrite::Capture("react-dom/client"),
        ]
    );
    let out = rewrite_chunk(FRAMEWORK_CHUNK).expect("the chunk carries signals");
    assert!(out.inert.is_empty(), "{:?}", out.inert);
    assert!(
        out.js
            .contains("globalThis.__lunaSagaPut(__lunaPutAction,e.dispatch)")
    );
    assert!(
        out.js
            .contains("e.createRoot=globalThis.__lunaCreateRoot=function(e,t){")
    );
    // One namespace, built once, registered under each id.
    assert!(out.js.ends_with(
        "\n;{const __lunaNs={_t: r, mt: m, pt: p, ft: y};globalThis.__LUNA_CAP&&(\
         globalThis.__LUNA_CAP(\"react\",__lunaNs),\
         globalThis.__LUNA_CAP(\"react/jsx-runtime\",__lunaNs),\
         globalThis.__LUNA_CAP(\"react-dom/client\",__lunaNs));}"
    ));
}

#[test]
fn a_chunk_without_any_signal_is_left_alone() {
    for src in [
        "var a=1;export{a as b};",
        // A call or a comparison of `createRoot` is not the assignment the tag needs.
        "ek.createRoot(Z9);if(m.createRoot==null){}",
        // The bare name is read by several chunks; only the one exporting it is the singleton.
        "o.outputDevices.activeDevice;",
        "console.log(1);",
    ] {
        assert!(chunk_rewrites(src).is_empty(), "{src}");
        assert!(rewrite_chunk(src).is_none(), "{src}");
    }
}

#[test]
fn a_signal_its_rewrite_finds_nothing_behind_is_reported_inert() {
    // The action type is there but not the restore saga; TIDAL changed the shape around it.
    let src = "console.log(`BOOTSTRAP_DONE`);";
    let out = rewrite_chunk(src).expect("the action type is a signal");
    assert_eq!(out.js, src);
    assert_eq!(out.inert, [ChunkRewrite::RouteVolumeRestore]);
    // A capture whose chunk exports nothing to capture.
    let src = "e.useState=function(){};";
    let out = rewrite_chunk(src).expect("the hook assignment is a signal");
    assert_eq!(out.js, src);
    assert_eq!(out.inert, [ChunkRewrite::Capture("react")]);
}

#[test]
fn captures_the_player_sdk_device_state() {
    // TIDAL's chunk as captured: one class instance with private fields,
    // exported through a specifier.
    let src = "import{f as e,t}from\"./state-BujoNwcN-BX37F7Lj.js\";\
               var g=new class{#e;#n=`shared`;set activeDevice(t){this.#e=t,this.#n=`shared`}\
               get activeDevice(){return this.#e}get deviceMode(){return this.#n}};\
               export{g as outputDevices};";
    assert_eq!(
        chunk_rewrites(src),
        [ChunkRewrite::Capture(SDK_OUTPUT_DEVICES)]
    );
    let out = rewrite_chunk(src).expect("the export is a signal").js;
    assert!(out.ends_with(
        r#"globalThis.__LUNA_CAP("@tidal-music/player/output-devices",{outputDevices: g});"#
    ));
}

// What the filter does to each kind of chunk, through the one call it makes.

#[test]
fn a_chunk_with_both_signals_gets_both_rewrites() {
    let src = format!("e.createRoot=function(e,t){{return 1}};{VOLUME_RESTORE}");
    let out = rewrite_chunk(&src)
        .expect("the fixture carries both signals")
        .js;
    assert!(out.contains("e.createRoot=globalThis.__lunaCreateRoot=function(e,t){"));
    assert!(out.contains("(globalThis.__lunaRestoreVolume||(__lunaSaved=>__lunaSaved))(Hd())"));
}

#[test]
fn a_create_root_assignment_alone_is_tagged_not_captured() {
    // React 18's react-dom/client wrapper, which TIDAL's entry chunk once carried while exporting
    // nothing: react-dom itself lives in the chunk that assigns `createPortal`.
    let src = "e.createRoot=t.createRoot,e.hydrateRoot=t.hydrateRoot;";
    assert_eq!(chunk_rewrites(src), [ChunkRewrite::TagCreateRoot]);
    let out = rewrite_chunk(src).expect("the assignment is a signal");
    assert!(out.inert.is_empty(), "{:?}", out.inert);
}

// The shape of the chunk that defines the SDK's API object: the bundler's export helper builds it from
// a table of getters named as the SDK's public functions, and the chunk exports the object under a
// minified name.
const SDK_CHUNK: &str = "var w=h({},{load:()=>m7,reset:()=>o7,setNext:()=>p7,startNativePlayer:()=>N7});\
                         export{w as o,p7 as F};";

#[test]
fn the_chunk_that_defines_the_sdk_api_has_its_exports_captured_under_its_id() {
    let out = rewrite_chunk(SDK_CHUNK)
        .expect("the getter table is a signal")
        .js;
    assert!(out.starts_with(SDK_CHUNK));
    assert!(out.ends_with(r#"globalThis.__LUNA_CAP("@tidal-music/player",{o: w, F: p7});"#));
}

#[test]
fn a_chunk_that_does_not_define_the_sdk_api_is_left_be() {
    // One of the two names is not the table: a chunk that merely mentions `setNext`.
    for partial in [
        "var a={setNext:()=>1};export{a as b};",
        "var a={startNativePlayer:()=>1};export{a as b};",
    ] {
        assert!(rewrite_chunk(partial).is_none(), "{partial}");
    }
}
