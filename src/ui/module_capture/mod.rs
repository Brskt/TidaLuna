//! Capture TIDAL's real React exports, for plugins to share, as a side effect of running its own
//! chunks: each chunk's content picks its rewrites (`chunk_rewrites`), and a chunk to capture is
//! oxc-parsed and gets a `globalThis.__LUNA_CAP(id, {...exports})` call per module id.
//!
//! Export capture misses `createRoot`: TIDAL assigns it onto a CJS exports object, and the bundler
//! decides whether the captured react-dom carries it. `tag_create_root` tags that assignment to
//! bind the host's root factory to a global instead. Both rewrites are no-ops on a miss.
//!
//! `tap_saga_put` reaches what no export carries either, the one path a saga's `put` takes
//! to the store; `route_volume_restore` hands the page-load choice between
//! TIDAL's saved volume and Rust's level to the early runtime; `end_stall_watchdog` lets a STOP
//! end TIDAL's stall watchdog; `disarm_sdk_reload` keeps the player SDK from loading the track
//! again when the network returns, which Rust already recovers from. No-ops on a miss too.
//!
//! `native_scroll`, `settle_drag_source` and `once_in_view` carry Inrixia's three fixes of the
//! libraries TIDAL bundles, no-ops on a miss as well.

use std::sync::Arc;

use cef::*;

use crate::ui::buffering_filter::{FilterOutcome, force_identity_encoding, new_buffering_filter};
use crate::ui::nav::RequestUrl;
use crate::ui::token_filter::userfree_to_string;

mod cursor;
mod epoch;
mod exports;
mod player;
mod react;
mod saga;

pub(crate) use epoch::{REWRITE_EPOCH, epoch_text};

use exports::append_capture;
use player::{blind_shaka, disarm_sdk_reload};
use react::{
    DND_RECONNECT, DND_SOURCE, IO_ONCE, IO_VISIBILITY, OS_CONTENTS, OS_VALID, native_scroll,
    once_in_view, settle_drag_source, tag_create_root,
};
use saga::{
    RESTORE_ACTION, SAGA_DISPATCH, SAGA_PUT, STOP_ACTION, end_stall_watchdog, route_volume_restore,
    tap_saga_put,
};

/// File name of a TIDAL `/assets/*.js` chunk, or `None` for any other URL.
fn asset_name(url: &RequestUrl) -> Option<&str> {
    let parsed = url.parsed()?;
    if parsed.scheme() != "https" || parsed.host_str() != Some(crate::ui::nav::HOST_DESKTOP) {
        return None;
    }
    parsed
        .path()
        .strip_prefix("/assets/")
        .filter(|n| n.ends_with(".js"))
}

/// Every TIDAL chunk goes through the filter, and its content decides what it gets: TIDAL regroups
/// its modules into differently named chunks between builds (2026.10.14 merged the `react-`,
/// `jsx-runtime-`, `react-dom-` and `store-` ones into `framework-`).
pub(crate) fn is_tidal_chunk(url: &RequestUrl) -> bool {
    asset_name(url).is_some()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ChunkRewrite {
    /// Vendored redux-saga: route its PUT runner through the host's tap.
    TapSagaPut,
    /// Tag the `createRoot` assignment, making the host's root factory reachable whatever the
    /// captured namespaces hold.
    TagCreateRoot,
    RouteVolumeRestore,
    EndStallWatchdog,
    /// Player SDK: its connection handler never listens.
    DisarmSdkReload,
    /// Make Shaka's MediaSource test answer no, whatever the global `MediaSource` holds.
    BlindShaka,
    /// overlayscrollbars-react: the host scrolls natively through `globalThis.__lunaNativeScroll`.
    NativeScroll,
    /// react-dnd: a drag source's null ref reconnects after the commit, not inside it.
    SettleDragSource,
    /// react-intersection-observer: a `triggerOnce` element already seen is not observed again.
    OnceInView,
    /// Append a capture of the chunk's exports under this module id.
    Capture(&'static str),
}

/// Module id the player SDK's output-devices module is captured under. Its one export is the
/// `outputDevices` singleton the SDK decides device calls from; `frontend/src/output-device.ts`
/// reads it under the same id.
pub(crate) const SDK_OUTPUT_DEVICES: &str = "@tidal-music/player/output-devices";

/// Module id the player SDK's API is captured under: the object a chunk exports that carries `setNext`,
/// `load`, `reset` and the rest under their own names (the namespace TIDAL's entry chunk imports as
/// `sdk`). `frontend/src/sdk-player.ts` reads it under the same id, by that shape, since the minified
/// name of the export changes with every build.
pub(crate) const SDK_PLAYER_API: &str = "@tidal-music/player";

/// The rewrites a chunk's content calls for, splices first and capture last (its parse reads the
/// spliced body). Each signal is a substring the minifier keeps: a React module's assignment onto
/// its CJS exports (`createRoot` only tags, its chunk can export nothing), or an SDK export name.
pub(crate) fn chunk_rewrites(js: &str) -> Vec<ChunkRewrite> {
    let assigns_create_root = js
        .match_indices(".createRoot=")
        .any(|(at, m)| js.as_bytes().get(at + m.len()) != Some(&b'='));
    let mut out = Vec::new();
    if js.contains(SAGA_PUT) && js.contains(SAGA_DISPATCH) {
        out.push(ChunkRewrite::TapSagaPut);
    }
    if assigns_create_root {
        out.push(ChunkRewrite::TagCreateRoot);
    }
    if js.contains(RESTORE_ACTION) {
        out.push(ChunkRewrite::RouteVolumeRestore);
    }
    if js.contains("timeout1:") && js.contains(STOP_ACTION) {
        out.push(ChunkRewrite::EndStallWatchdog);
    }
    // Asked of the player SDK's chunk, not of the pattern: a changed class is then reported.
    let player_sdk = js.contains("setNext:()=>") && js.contains("startNativePlayer:()=>");
    if player_sdk {
        out.push(ChunkRewrite::DisarmSdkReload);
    }
    if js.contains(".ManagedMediaSource||") && js.contains(".isTypeSupported)}") {
        out.push(ChunkRewrite::BlindShaka);
    }
    if js.contains(OS_CONTENTS) && js.contains(OS_VALID) {
        out.push(ChunkRewrite::NativeScroll);
    }
    if js.contains(DND_SOURCE) && js.contains(DND_RECONNECT) {
        out.push(ChunkRewrite::SettleDragSource);
    }
    if js.contains(IO_VISIBILITY) && js.contains(IO_ONCE) {
        out.push(ChunkRewrite::OnceInView);
    }
    for (carries, id) in [
        (js.contains(".useState="), "react"),
        (js.contains(".jsxs="), "react/jsx-runtime"),
        (js.contains(".createPortal="), "react-dom/client"),
        (player_sdk, SDK_PLAYER_API),
        (js.contains(" as outputDevices"), SDK_OUTPUT_DEVICES),
    ] {
        if carries {
            out.push(ChunkRewrite::Capture(id));
        }
    }
    out
}

#[derive(Debug)]
pub(crate) struct RewrittenChunk {
    pub(crate) js: String,
    /// The rewrites whose signal was there but whose pattern was not: TIDAL changed the code
    /// around a signal, and that rewrite left the chunk as it came.
    pub(crate) inert: Vec<ChunkRewrite>,
}

/// The filter below calls nothing else: what it does to a chunk is testable without a CEF
/// response. `None` for a chunk that carries no signal, which goes through as it came.
pub(crate) fn rewrite_chunk(js: &str) -> Option<RewrittenChunk> {
    let rewrites = chunk_rewrites(js);
    if rewrites.is_empty() {
        return None;
    }
    let mut body = js.to_string();
    let mut inert = Vec::new();
    let mut ids = Vec::new();
    for rewrite in rewrites {
        let splice: fn(&str) -> String = match rewrite {
            ChunkRewrite::TapSagaPut => tap_saga_put,
            ChunkRewrite::TagCreateRoot => tag_create_root,
            ChunkRewrite::RouteVolumeRestore => route_volume_restore,
            ChunkRewrite::EndStallWatchdog => end_stall_watchdog,
            ChunkRewrite::DisarmSdkReload => disarm_sdk_reload,
            ChunkRewrite::BlindShaka => blind_shaka,
            ChunkRewrite::NativeScroll => native_scroll,
            ChunkRewrite::SettleDragSource => settle_drag_source,
            ChunkRewrite::OnceInView => once_in_view,
            ChunkRewrite::Capture(id) => {
                ids.push(id);
                continue;
            }
        };
        let spliced = splice(&body);
        if spliced == body {
            inert.push(rewrite);
        }
        body = spliced;
    }
    if !ids.is_empty() {
        let captured = append_capture(&body, &ids);
        if captured == body {
            inert.extend(ids.into_iter().map(ChunkRewrite::Capture));
        }
        body = captured;
    }
    Some(RewrittenChunk { js: body, inert })
}

/// Sizes the first allocation only; the buffer itself grows unbounded.
const CHUNK_CAPACITY: usize = 256 * 1024;

wrap_resource_request_handler! {
    pub(crate) struct CaptureRequestHandler;

    impl ResourceRequestHandler {
        fn on_before_resource_load(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            _callback: Option<&mut Callback>,
        ) -> ReturnValue {
            // The JS has to be parseable as plaintext.
            if let Some(req) = request {
                force_identity_encoding(req);
            }
            ReturnValue::CONTINUE
        }

        fn resource_response_filter(
            &self,
            _browser: Option<&mut Browser>,
            _frame: Option<&mut Frame>,
            request: Option<&mut Request>,
            response: Option<&mut Response>,
        ) -> Option<ResponseFilter> {
            let mime = response
                .as_ref()
                .map(|r| {
                    let m = r.mime_type();
                    userfree_to_string(&m)
                })
                .unwrap_or_default();
            if !mime.contains("javascript") {
                return None;
            }
            let url = RequestUrl::new(
                request
                    .as_ref()
                    .map(|r| userfree_to_string(&r.url()))
                    .unwrap_or_default(),
            );
            let name = asset_name(&url)?.to_string();
            Some(new_buffering_filter(
                CHUNK_CAPACITY,
                Arc::new(move |body| {
                    let Ok(js) = std::str::from_utf8(&body) else {
                        return FilterOutcome::Emit(body);
                    };
                    let Some(out) = rewrite_chunk(js) else {
                        return FilterOutcome::Emit(body);
                    };
                    for rewrite in &out.inert {
                        crate::verr!(
                            "[CAPTURE] {name}: {rewrite:?} found its signal but not its pattern"
                        );
                    }
                    FilterOutcome::Emit(out.js.into_bytes())
                }),
            ))
        }
    }
}

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture.rs"]
mod tests;

#[cfg(test)]
#[path = "../../../tests/unit/ui/module_capture/fixture.rs"]
mod fixture;
