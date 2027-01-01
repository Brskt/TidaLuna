//! What the tests of `src/ui/module_capture/` share, attached once to its `mod.rs` by `#[path]`.

use std::path::Path;

// TIDAL's saved-volume restore and the saga beside it, verbatim from the shipped bundle
// (index-QBitWpxd.js).
pub(super) const VOLUME_RESTORE: &str = "function*JDe(){yield L(`BOOTSTRAP_DONE`);let e=yield z(Hd);\
if(!e)return;let t=yield H(fp),n=yield H(em),r=yield H(hm);t!==e.mute&&(yield U(yi())),\
n!==e.volume&&(yield U(Ai({volume:e.volume}))),r!==e.volumeUnmute&&(yield U(ca({volume:\
e.volumeUnmute})))}";
pub(super) const PLAYER_RESTORE: &str = "function*YDe(){yield L(`BOOTSTRAP_DONE`);let e=yield z(wf);\
if(!e||(yield H(Fg)))return;let t=yield H(Ah);if(t?.productId!==e.mediaId||t.productType!==\
e.mediaType)return;let n=nD()-e.setTime;e.mediaTimestamp>=0&&(yield z(D6,t,{assetPosition:\
e.mediaTimestamp,autoplay:e.currentlyPlaying&&n<15e3}))}";

/// Parses as a module, as the page's chunks do: an unbalancing splice fails here, not in the page.
pub(super) fn parses(js: &str) -> bool {
    let allocator = oxc::allocator::Allocator::default();
    let source_type = oxc::span::SourceType::from_path(Path::new("chunk.mjs")).unwrap();
    let parsed = oxc::parser::Parser::new(&allocator, js, source_type).parse();
    !parsed.fatal_error && parsed.diagnostics.is_empty()
}
