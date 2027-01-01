// Bootstrap MUST be first - sets up globals before @luna/core imports.
import "./bootstrap";

import { createApplicationController } from "./controllers/application";
import { createAudioHack } from "./controllers/audio";
import { pinLogout } from "./controllers/logout";
import { createNavigationController } from "./controllers/navigation";
import { createPlaybackController } from "./controllers/playback";
import type { LoadOwner } from "./controllers/playback";
import { createUserSession } from "./controllers/session";
import { createUserSettings } from "./controllers/settings";
import { createWindowController } from "./controllers/window";
import { createTidalConnectController, createRemoteDesktopController, setupConnectEventListeners } from "./connect";
import { createNativePlayerComponent, intentOfTrackList, moveOf, pickOf, PRELOAD_ITEM, unloadBeforeNext } from "./controllers/player";
import { sdkPlayer, startSdkPlayer } from "./sdk-player";
import type { LoadRefusal, TrackListPayload } from "./controllers/player";
import { followCastQueue, isCastQueue } from "./connect/middleware";
import { castOwnsPlayer, noteCastState, shownCast } from "./connect/cast-indicator";
import { castShowsModes } from "./connect/modes";
import { updatePlaybackState } from "./controllers/mediasession";
import { proxySetPlaying, proxyStalled, proxySetTime, proxySetDuration, proxyReset, proxyIdle, proxyFail, proxyEnded, proxyOwnerSrc, isSelfLoad } from "./audio-proxy";
import { askRefusedAgain, playOnRefusal, refusalDelivered, refusalStands, refusePlayback } from "./refuse-playback";
import { installSdkFetchObserver, productOfStream } from "./sdk-playbackinfo";
import { isStoreNotPublished } from "../plugins/lib/src/redux/storeNotPublished";
import { exclusiveRefusal, showConnectionNotice, showErrorBanner } from "./banner";
import { createNetworkRetry } from "./network-retry";
import { playsTheTrackBefore, waitsForAudio } from "./play-intent";
import { bannerScreen, deliverStoreRepair, observeMutations } from "./store-repair";
import { followCommittedVolume, isOutputLevelReport, mirrorRustLevel, resyncOutputLevel } from "./volume";
import { followNormalization } from "./loudness";
import { beginStateWrite, settleStateWrite, type StateWrite } from "./state-write";
import { followCommittedOutput } from "./output-device";
import { letClicksThroughTheRing } from "./ui/play-button";
import { initWindowControls } from "./ui/window-controls";
import { watchCodecState } from "./video/codec-state";
import { clipActive, reassertClipState } from "./video/clip-driver";
import { invokeIpc, invokeIpcAs, sendIpc, sendIpcAs, isLoginCallback, onIpcEvent } from "./ipc";
import { initPerfOverlay } from "./debug/perf-overlay";

// @luna/core and @luna/lib - safe to import after bootstrap
import { defineHostModule, initCore, modules, LunaPlugin } from "../render/src";
import * as LunaCore from "../render/src";
import * as LunaLib from "../plugins/lib/src";
import * as InrixiaHelpers from "@inrixia/helpers";
import * as LibNative from "../plugins/lib.native/src/index.native";
import { withOwnedListeners } from "./plugins/listener-owner";
import { LunaPlugin as HostPlugin } from "./plugins/luna-plugin";

// Top level, before any plugin loads (`jsrt.load_plugins` is awaited in `init`, below): a plugin
// that took the slot first would see every answer the page's `fetch` returns.
installSdkFetchObserver();

// Synchronous initialization: expose nativeInterface immediately for Tidal
// to detect desktop mode before its own scripts run.
window.nativeInterface = {
    application: createApplicationController(),
    audioHack: createAudioHack(),
    chromecast: undefined,
    features: { chromecast: false, tidalConnect: true, remoteDesktop: true },
    navigation: createNavigationController(),
    playback: createPlaybackController(() => networkRetry.unanswered(), (productId) => !isSelfLoad() && rustHoldsTrack(productId)),
    remoteDesktop: createRemoteDesktopController(),
    tidalConnect: createTidalConnectController(() => require("../plugins/lib/src/redux/store").store.getState()),
    userSession: createUserSession(),
    userSettings: createUserSettings(),
    window: createWindowController(
        window.__TIDALUNAR_WINDOW_STATE__ || { isMaximized: false, isFullscreen: false }
    ),
};
window.NativePlayerComponent = createNativePlayerComponent();

// Binds the TIDAL Connect relays at bundle load. Nothing here waits for the store (the lib's lazy
// proxy); the state snapshot inside does, and reports its own failure.
try {
    const { store } = require("../plugins/lib/src/redux/store");
    setupConnectEventListeners(store);
} catch {
    // Only a store module that fails to load lands here, and nothing binds the relays afterwards.
}

// Live perf overlay (debug tool) - active only when Rust set the flag (env TIDALUNAR_PERF).
if ((window as { __TIDALUNAR_PERF__?: boolean }).__TIDALUNAR_PERF__) {
    initPerfOverlay();
}

// The SDK's name for an output that refuses exclusive mode, whatever the reason.
const EXCLUSIVE_REFUSED = "deviceexclusivemodenotallowed";
// Bridge event types that map 1:1 (event.t === trigger name, no seq).
const PASSTHROUGH_EVENTS = new Set([
    "devices", "devicedisconnected",
    "deviceformatnotsupported", "devicelocked", "devicenotfound",
    "deviceunknownerror", "mediaformat", "version", "mediaerror",
    "deviceasiodrivernotfound", "deviceasioformatunsupported",
    "deviceasioinitfailed", "deviceasiorateunsupported",
    "deviceexclusiveformatunsupported",
    "deviceasiobackenddied", "deviceexclusivebackenddied",
]);
// Names Rust emits that this bridge handles by itself. Listing them is what lets the arm at the
// end of the dispatch treat every other unknown name as drift rather than as noise.
const IGNORED_EVENTS = new Set(["volume", "heldduration"]);
// Monotonic, like the stamp it is compared with: a wall clock stepped back would hold the
// throttle shut for the whole step. -Infinity because `performance.now()` is near 0 at start.
let _lastTimeDispatch = -Infinity;
let _forceTimeDispatch = false;
// Let the load delegate (player.ts) bypass the 250ms time throttle for the
// first report of a fresh load: the bar snaps to the new track's start
// instead of holding the previous track's position (mirrors the SEEK arm).
(window as any).__LUNAR_FORCE_TIME_DISPATCH__ = () => {
    _forceTimeDispatch = true;
};

// Short aliases used by the Rust bridge -> SDK event names (carry seq).
const SEQ_EVENTS: Record<string, string> = {
    "time": "mediacurrenttime",
    // The page's own: the SDK holds its load()'s position until that load resolves (player.ts).
    "starttime": "mediastarttime",
    "duration": "mediaduration",
    "state": "mediastate",
};
// TIDAL's own value, `undefined` while its store is not published yet.
const storePlaybackState = (): unknown => {
    try {
        const { store } = require("../plugins/lib/src/redux/store");
        return store.getState()?.playbackControls?.playbackState;
    } catch (_) {
        return undefined;
    }
};
// Mediaformat bridge: latest format data from Rust player (playbackInfo fallback)
(window as any).__LUNAR_MEDIA_FORMAT__ = null;
let _mediaFormatResolvers: Array<(data: any) => void> = [];
(window as any).__LUNAR_AWAIT_MEDIA_FORMAT__ = () => new Promise<any>(resolve => {
    _mediaFormatResolvers.push(resolve);
});
(window as any).__LUNAR_RESET_MEDIA_FORMAT__ = () => {
    (window as any).__LUNAR_MEDIA_FORMAT__ = null;
    for (const r of _mediaFormatResolvers) r(null);
    _mediaFormatResolvers = [];
};

// Rust's latest state. A track it stopped or finished is no longer in its player.
let rustState = "stopped";
const rustHolds = () => rustState !== "stopped" && rustState !== "completed";
const rustHoldsTrack = (productId: string) => rustHolds() && (window as any).__LUNAR_RUST_PRODUCT_ID__ === productId;

const networkRetry = createNetworkRetry({
    store: () => require("../plugins/lib/src/redux/store").store,
    castOwns: castOwnsPlayer,
    holdStale: (productId, ofSdk) => {
        // The SDK's own player has a load of its own under way, which a pause would start silent.
        if (ofSdk && !isSelfLoad()) return;
        const held = (window as any).__LUNAR_RUST_PRODUCT_ID__;
        // Rust can still be heard while out of audio, mid-seek or opening its output.
        if (rustHolds() && rustState !== "paused" && held !== undefined && held !== productId) sendIpc("player.pause_own");
    },
    holds: rustHoldsTrack,
    replaySelfLoad: (productId) => window.nativeInterface.playback.replaySelfLoad(productId),
    announcement: () => window.nativeInterface.playback.announcement(),
    dropPreload: () => void sdkPlayer()?.setNext(undefined).catch((e) => console.error("[luna] dropping the failed preload:", e)),
});

// Whether the last track to end was a cast's. This page's queue misses a cast's track whose lookup failed.
let castCompleted = false;

window.__TIDALUNAR_PLAYER_PUSH__ = (events: any[]) => {
    if (!Array.isArray(events)) return;
    const bridge = window.NativePlayerComponent;
    if (!bridge || typeof bridge.trigger !== "function") return;
    // A batch carrying a track change carries the new track's first position behind
    // it. That position is the one report the 250ms throttle must not drop: the
    // window it would wait out was armed by the OUTGOING track's last tick. Left
    // alone, the bar keeps rendering the old position under the new track. Armed
    // before the loop rather than from the "completed" arm; the order of the two in
    // the batch does not matter. Same carve-out load() and SEEK already take,
    // applied to the transition, which goes through neither.
    //
    // Both halves are required. Arming on "completed" alone leaks: a natural track
    // end in exclusive or ASIO output sends the state with no position beside it,
    // and the flag would then sit armed until some unrelated later report spent it.
    let _hasTransition = false;
    let _hasTime = false;
    for (const e of events) {
        if (!e || typeof e !== "object") continue;
        if (e.t === "time") _hasTime = true;
        else if (e.t === "state" && e.v === "completed") _hasTransition = true;
    }
    if (_hasTransition && _hasTime) {
        _forceTimeDispatch = true;
    }
    // One event's handling, apart from its neighbours': a consumer that throws (the SDK's listeners
    // run inside `bridge.trigger`) must not cost the events behind it, whose `state` or `duration`
    // the SDK waits on.
    const handle = (event: any): void => {
        if (!event || typeof event !== "object") return;
        const type = event.t;
        // The SDK's native player has heard this event already (see `completed` below).
        let toNative = false;
        // A state told to the plugins, and during a cast written into TIDAL's store, once the SDK
        // has heard it.
        let stateWrite: StateWrite | undefined;
        if (type === "mediaformat") {
            (window as any).__LUNAR_MEDIA_FORMAT__ = event.v;
            for (const r of _mediaFormatResolvers) r(event.v);
            _mediaFormatResolvers = [];
        }
        if (type === "time" || type === "starttime") {
            proxySetTime(event.v);
            const now = performance.now();
            // A load opened paused sends no later tick: its start is never throttled.
            if (_forceTimeDispatch || type === "starttime" || now - _lastTimeDispatch >= 250) {
                _forceTimeDispatch = false;
                _lastTimeDispatch = now;
                try {
                    const { store } = require("../plugins/lib/src/redux/store");
                    store.dispatch({ type: "playbackControls/TIME_UPDATE", payload: event.v });
                } catch (_) {}
            }
        } else if (type === "duration" || type === "heldduration") {
            const product = typeof event.product === "string" ? event.product : undefined;
            // Rust announces this for every load, even one with no length (src/player/thread/load/):
            // it is how the page learns which track Rust holds. States carry no track; `PlayState`
            // reads it when `active` arrives, to know whose time the segment it opens is.
            // `heldduration` does not reach the SDK, which awaits the length of a newer load.
            (window as any).__LUNAR_RUST_PRODUCT_ID__ = product;
            proxySetDuration(event.v, product);
            if (event.v > 0) {
                refusalDelivered(product);
                networkRetry.loaded(product);
            }
        } else if (type === "volume") {
            // The OS mixer moved the level: mirrored as a controller's move is. A store not yet
            // there misses it, and the page catches up with it once the store is found.
            try {
                const { store } = require("../plugins/lib/src/redux/store");
                if (isOutputLevelReport(event.v)) mirrorRustLevel(store, event.v);
            } catch (e) {
                if (!isStoreNotPublished(e)) throw e;
            }
        } else if (type === "state") {
            noteCastState(!!event.cast);
            stateWrite = beginStateWrite(event.v, !!event.cast, storePlaybackState);
            const playing = event.v === "active";
            rustState = event.v;
            // A cast's tracks are named in Connect's space, which is never compared with this page's:
            // under a cast no track Rust holds can be named here.
            if (event.cast) (window as any).__LUNAR_RUST_PRODUCT_ID__ = undefined;
            (window as any).__TL_PLAYING__ = playing;
            updatePlaybackState(playing);
            if (event.v === "completed") {
                castCompleted = !!event.cast;
                // Read before the SDK's player hears `completed`: it forgets the staged next there.
                if (!event.cast && bridge.hasStagedNext?.()) networkRetry.advancing();
                // `cast`: a TIDAL Connect controller owns the player, so the track that ended
                // is one this queue never chose, and the controller has its next already.
                // `_selfLoad` cannot say so: it names the last load THIS page issued.
                if (isSelfLoad() && !event.cast) {
                    // A self-loaded track ends in Rust; the element TIDAL plays never would. Say it
                    // on that element, and TIDAL's own end-of-track path (the preloaded track's swap,
                    // the queue's repeat modes, the autoplay mix after the last one) runs as for any
                    // track.
                    // The SDK's native player hears it first, while it is not the active player: the
                    // `ended` below can make it one (TIDAL's switch to a track it preloaded there), and
                    // an active native player takes a `completed` for its own and transitions a second time.
                    bridge.trigger("mediastate", event.v, event.seq);
                    toNative = true;
                    proxyEnded();
                } else if (event.cast) {
                    proxyReset();
                } else {
                    proxyIdle();
                }
            } else if (event.v === "idle") {
                proxyStalled();
            } else {
                proxySetPlaying(playing);
            }
            // The idle player's state, the release's Stopped among them, is not the clip's.
            if (clipActive()) reassertClipState();
        }
        const mapped = SEQ_EVENTS[type];
        const leftExclusive = exclusiveRefusal(type);
        const loadOwner: LoadOwner = type === "mediaerror" ? window.nativeInterface.playback.loadOwner(event.v?.productId) : "foreign";
        if (type === "medianetworklost") {
            // Once its load resolved, the SDK reports a loss itself (PENetwork on the `idle` Rust sends
            // next). Before that its load() still awaits a length and TIDAL's watchdog an IDLE; a
            // self-load or a cast's track is no session of its own: the refusal ends those.
            if (event.v?.announced && !event.cast && !isSelfLoad()) bridge.trigger("mediamaxconnectionsreached");
            else refusePlayback("TidaLunar cannot play music without an internet connection. Please try again when you're connected.");
        } else if (type === "medianetworklink") {
            // Rust's word on the connection. `notice`: the change lasted long enough to be told. A page
            // whose store is not there yet asks again once it is (`player.normalization`).
            const { store } = require("../plugins/lib/src/redux/store");
            if (event.v?.notice) showConnectionNotice(store, !!event.v.online);
            if (event.v?.online) networkRetry.online();
            else networkRetry.offline();
        } else if (type === "mediacastowned") {
            // Rust refused a load: a TIDAL Connect controller owns the player. `load` names the
            // SDK load refused (none for a self-load, which the SDK does not wait on). The SDK
            // waits with no timeout, and 0 is its unknown-duration sentinel. No seq: the refusal
            // minted no generation, and the cast's events must keep outranking it.
            const sdkLoad = event.v?.load !== undefined;
            // Before the duration that settles the load: the SDK's autoplay runs off that await,
            // and its play is for the refused track, which would resume the cast's instead.
            const refusal: LoadRefusal | undefined = sdkLoad ? bridge.refuseLoad?.(event.v.load) : undefined;
            if (!sdkLoad || refusal?.kind === "pick") {
                refusePlayback("App is being controlled via another client. Disconnect to control the app again.");
                if (sdkLoad) bridge.trigger("mediaduration", 0);
            } else if (refusal?.kind === "automatic") {
                // Nobody asked, nobody is told; the transport stays the cast's.
                bridge.settleLoad?.(0);
                try {
                    const { store } = require("../plugins/lib/src/redux/store");
                    followCastQueue(store, refusal.productId);
                } catch (_) {}
            } else if (refusal?.kind === "moved") {
                // The cast answers the listener's step as the controller's own: nothing to tell,
                // and the SDK's play of its reload stays off the cast.
                bridge.settleLoad?.(refusal.duration);
            }
        } else if (type === "mediacastrouted") {
            // A load the TIDAL Connect controller's queue plays: a listener's pick, as the
            // controller's own pick would be, or the track the cast already plays. Settled as one
            // that ran, with the catalog's length (`routeLoad`; `moved` in LoadRefusal says why).
            const duration = bridge.routeLoad?.(event.v?.load, event.v?.position);
            if (typeof duration === "number") {
                bridge.settleLoad?.(duration);
                // TIDAL's load() resumes on that length in an earlier microtask and writes its start, 0,
                // into the SDK and the store: the cast's position is written after it.
                queueMicrotask(() => {
                    const position = bridge.takeCastPosition?.();
                    if (typeof position !== "number") return;
                    try {
                        bridge.trigger("mediacurrenttime", position);
                        const { store } = require("../plugins/lib/src/redux/store");
                        store.dispatch({ type: "playbackControls/TIME_UPDATE", payload: position });
                    } catch (e) {
                        console.error("[bridge] cast position not shown:", e);
                    }
                });
            }
        } else if (type === "mediaerror" && event.v?.errorCode === "no_connection") {
            // Rust got no answer for a load. The SDK's load() stays pending, as it does when its own
            // request gets none. TIDAL's error for that case is raised here, which arms the retry.
            if (loadOwner === "superseded") return;
            networkRetry.unanswered(event.v?.productId);
        } else if (loadOwner !== "foreign") {
            // Rust could not load a track this page loaded itself. The SDK never heard of it, and
            // nothing refuses it but this page: raw, the failure reaches no listener while TIDAL's
            // native player is unbuilt, and where it does it reads as a native track's, a banner
            // beside ours that stops nothing. A track the listener has left is refused no more,
            // and the failure is dropped rather than put under the track they moved to.
            if (loadOwner === "current") {
                refusePlayback(
                    "TidaLunar could not load this track. Please try again or pick another one.",
                    String(event.v?.productId ?? ""),
                    event.v?.cause,
                );
            }
        } else if (type === "playunanswered") {
            window.nativeInterface.playback.replayUnanswered();
        } else if (mapped) {
            try {
                if (!toNative) bridge.trigger(mapped, event.v, event.seq, event.product);
            } finally {
                // Here, once the SDK has written its own: a listener of its that throws still
                // leaves the state told.
                if (stateWrite) {
                    settleStateWrite(stateWrite, storePlaybackState, (action) => {
                        try {
                            const { store } = require("../plugins/lib/src/redux/store");
                            store.dispatch(action);
                        } catch (_) {}
                    });
                }
            }
        } else if (type === "mediaerror" && event.v?.cause !== undefined) {
            // A device failure ended a track the SDK loaded: the device event before it already
            // reached the SDK, whose banner says why. Raw, this one would add an "unreadable file".
            // The one refusal kept from the SDK (below) reaches it here, once it did end the track.
            if (exclusiveRefusal(event.v.cause) !== undefined) bridge.trigger(EXCLUSIVE_REFUSED);
        } else if (leftExclusive !== undefined) {
            // Rust plays on in shared. Told of it, TIDAL stops the track with no player left to
            // leave exclusive with: the switch stays on, each play refused again. The transient
            // `devicelocked` still goes through: leaving there would never re-arm exclusive.
            const { store } = require("../plugins/lib/src/redux/store");
            // TIDAL saves the mode it commits, which a restart restores.
            store.dispatch({ type: "player/SET_DEVICE_MODE", payload: "shared" });
            // Not "PLAYBACK": the track resumes in shared at once, which would clear the banner unseen.
            showErrorBanner(store, "OTHER", leftExclusive);
        } else if (PASSTHROUGH_EVENTS.has(type)) {
            // `productId` is this bridge's own: the SDK's native player reads `error` and `errorCode`.
            bridge.trigger(type, type === "mediaerror" ? { error: event.v?.error, errorCode: event.v?.errorCode } : event.v);
            if (type === "mediaerror") {
                // Rust has published this since the bridge was written and it stopped at the
                // SDK delegate, leaving the element it describes unaware. Kept deliberately:
                // this is how player-side errors reach the client.
                proxyFail();
            }
            if (
                type === "deviceasiodrivernotfound" ||
                type === "deviceasioformatunsupported" ||
                type === "deviceasioinitfailed" ||
                // A dead control thread is the strongest case this branch exists for: whatever
                // killed it is in the driver or the path reaching it, so a restart that re-seeds
                // ASIO walks straight back into it. The exclusive twin is deliberately absent
                // above, its own clear reading "the device cannot do exclusive", which a panic
                // says nothing about.
                type === "deviceasiobackenddied"
            ) {
                // ASIO failed; Rust fell back to shared output. Clear the flag AND persist it,
                // keeping a restart from re-seeding ASIO and re-entering the failing path.
                (window as any).__TIDALUNAR_ASIO__ = false;
                sendIpc("settings.asio", false);
            }
        } else if (!IGNORED_EVENTS.has(type)) {
            // A name Rust emits that nothing above claims is dropped without a trace, which is
            // exactly how two backend-death events reached no listener at all. The updater's
            // dispatch learned the same lesson and keeps a warn of its own for it.
            console.warn(`[bridge] unhandled player event: ${type}`);
        }
    };
    for (const event of events) {
        try {
            handle(event);
        } catch (e) {
            console.error("[bridge] player event failed:", event?.t, e);
        }
    }
};
console.log("Native Interface exposed (sync)");

// The fetch pin and the XHR pin live in frontend/early-runtime/ (on_context_created).

const init = async () => {
    const now = performance.now();
    initWindowControls();
    letClicksThroughTheRing();
    console.log("Native Interface initialized in", performance.now() - now, "ms");

    if (isLoginCallback()) {
        // Bundle runs on /login/auth but TIDAL's React app isn't mounted yet.
        // Rust emits jsrt.post_login_init when the SPA navigates to the app.
        const unsub = onIpcEvent("jsrt.post_login_init", () => {
            unsub();
            setTimeout(init, 0);
        });
        return;
    }

    try {
        await initCore();
    } catch (e) {
        console.error("[luna] initCore() failed:", e);
        return;
    }
    console.log("[luna] Core initialized - Redux store discovered, modules populated");
    const { store } = require("../plugins/lib/src/redux/store");

    // The level this install plays, which another account's page, a controller or the OS mixer
    // may have set while no store could mirror it.
    resyncOutputLevel(store).catch((e) =>
        console.error("[luna] Output level resync failed:", e),
    );

    // The native menu's Log Out calls this. Read now, before `jsrt.load_plugins`, because a
    // plugin can overwrite `__lunaRawDispatch` afterwards.
    pinLogout(window, store.__lunaRawDispatch);

    // Repairs Rust made at launch (settings.db, plugins.db), asked for here where the banner can
    // land. Rust keeps them until the banner is on the screen; a page that dies first leaves them
    // for the next.
    deliverStoreRepair(
        store,
        () => invokeIpc("settings.store_repair"),
        bannerScreen(document, observeMutations),
        () => sendIpc("settings.store_repair_ack"),
    ).catch((e) => console.error("[luna] Store repair notice failed:", e));

    // SDK middleware doesn't reach Rust player for DASH/AAC - intercept Redux actions.
    {
        const { bridgeHooks } = require("../render/src/exposeTidalInternals.patchAction");
        const add = (action: string, cb: Function, registry: Record<string, Set<Function>> = bridgeHooks.dispatch) => {
            registry[action] ??= new Set();
            registry[action].add(cb);
        };
        add("playbackControls/PLAY", () => {
            // A clip's play, pause, stop and seek are its element's, which TIDAL's Shaka drives.
            if (clipActive()) return;
            if (networkRetry.play()) return true;
            // A track this page refused asks for the load again, and Rust's own track stays as it is.
            // The Play is cancelled: it goes out again once the track is loaded.
            switch (playOnRefusal()) {
                case "retry":
                case "wait":
                    return true;
                case "resume":
                    break;
            }
            if (playsTheTrackBefore(store.getState()?.playbackControls, (window as any).__LUNAR_RUST_PRODUCT_ID__)) return;
            // Self-load (DASH/AAC) keeps its direct path. An SDK track's Play that TIDAL's own reload
            // starts is left to it (`playRoute`); any other goes through the deduped intent, as TIDAL
            // sometimes resumes via stop+load(same) without calling nativePlayer.play().
            if (isSelfLoad()) sendIpc("player.play");
            else {
                const native = window.NativePlayerComponent as any;
                if (!native?.deferToSdk?.({ castShown: castShowsModes() })) native?.setDesiredPlayback?.(true);
            }
        });
        // The space bar. TIDAL's saga puts the Play or Pause, where no hook above hears it, and reads a
        // stall as paused: outside PLAYING this sends what the on-screen button would.
        const toggle = () => {
            const controls = store.getState()?.playbackControls;
            if (clipActive() || controls?.playbackState === "PLAYING") return;
            store.dispatch({ type: waitsForAudio(controls) ? "playbackControls/PAUSE" : "playbackControls/PLAY" });
            return true;
        };
        add("playbackControls/TOGGLE_PLAYBACK", toggle);
        add("playbackControls/TOGGLE_PLAYBACK", toggle, bridgeHooks.put);
        // During a cast the player bar shows the controller's modes: a click there asks the receiver,
        // which changes them for the phone too, and the bar follows what the cast then reports.
        add("playQueue/TOGGLE_SHUFFLE", () => {
            if (!castShowsModes()) return;
            sendIpc("connect.receiver.toggle_shuffle");
            return true;
        });
        add("playQueue/TOGGLE_REPEAT_MODE", () => {
            if (!castShowsModes()) return;
            sendIpc("connect.receiver.cycle_repeat");
            return true;
        });
        // TIDAL dispatches this for one thing, a click on a row of its sound outputs, even on a System
        // Default already in use, which sends Rust no device. It ends the cast shown; the click goes on.
        add("remotePlayback/DISCONNECT_ALL_DEVICES", () => {
            const cast = shownCast();
            if (cast) sendIpc("connect.receiver.end_cast", cast.id);
        });
        add("playbackControls/PAUSE", () => {
            if (clipActive()) return;
            if (!isSelfLoad()) (window.NativePlayerComponent as any)?.setDesiredPlayback?.(false);
        });
        // The mix TIDAL starts at the end of its queue. After a cast's track the controller says what comes
        // next, and the mix would take the page away from the cast. This PC's own queue keeps its mix, even
        // with a device connected.
        add(
            "mix/PLAY_MIX",
            (p: { isAutoPlay?: boolean } | undefined) =>
                p?.isAutoPlay === true && shownCast() !== null && (castCompleted || isCastQueue(store.getState().playQueue)),
            bridgeHooks.put,
        );
        // Under a cast, a load is the controller's to ask for.
        const loadsAgain = (product: string) => {
            if (!castOwnsPlayer()) window.nativeInterface.playback.loadsAgain(product);
        };
        // TIDAL puts this at the start of every load it begins (its pick, its Play on a stopped transport),
        // naming the product, and the SDK's own retries of a request put nothing: the one signal that the
        // listener asked for the product again. A product this page refused is then asked for once more.
        add(
            "playbackControls/PREFILL_MEDIA_PRODUCT_TRANSITION",
            (p: { mediaProduct?: { productId?: unknown } } | undefined) => {
                const product = String(p?.mediaProduct?.productId ?? "");
                if (askRefusedAgain(product)) window.nativeInterface.playback.replaySelfLoad();
                else {
                    networkRetry.picked(product);
                    loadsAgain(product);
                }
            },
            bridgeHooks.put,
        );
        // When a track ends in the SDK's native player, the SDK moves on by itself to a stream Shaka
        // prepared, with no prefill. A track this page loaded has its own rule (`onHandoff`), and a
        // transition that follows the SDK's reload of it must not start it over.
        add(
            "playbackControls/MEDIA_PRODUCT_TRANSITION",
            (p: { mediaProduct?: { productId?: unknown } } | undefined) => {
                const product = String(p?.mediaProduct?.productId ?? "");
                if (!isSelfLoad() && productOfStream(proxyOwnerSrc()) === product) loadsAgain(product);
            },
            bridgeHooks.put,
        );
        add("player/ERROR", (p: { errorId?: unknown; errorCode?: unknown } | undefined) => networkRetry.failed(p), bridgeHooks.put);
        add("playQueue/SET_REPEAT_MODE", () => networkRetry.keepsRepeat(), bridgeHooks.put);
        // Previous past the first seconds of a track is a SEEK TIDAL's saga puts.
        add("playbackControls/SEEK", () => networkRetry.stays(), bridgeHooks.put);
        // TIDAL stops by resetting the SDK's players. The native player's reset() sends Rust a stop
        // only for a session it loaded itself, and Shaka's only unloads the element. A track this
        // page loaded (Rust's, behind an element that mirrors it) kept playing under a stopped
        // transport. Both rails: a dispatched STOP (this page's refusals) and the one TIDAL's saga
        // puts after a queue clear. Rust drops the stop while a cast owns the player.
        const stopSelfLoad = () => {
            if (clipActive()) return;
            if (isSelfLoad()) sendIpc("player.stop");
        };
        add("playbackControls/STOP", stopSelfLoad);
        add("playbackControls/STOP", stopSelfLoad, bridgeHooks.put);
        // TIDAL's "play this" signal fires BEFORE the selected track's load (async
        // getPlaybackInfo gap) while the OLD track is still committed; resuming here audibly
        // replays the OLD track (the "bleed"). Request auto-play on the SELECTED track's
        // load instead of a separate play: fixes the bleed and the startup first-play.
        add("playQueue/ADD_TRACK_LIST_TO_PLAY_QUEUE", (p: TrackListPayload) => {
            const bridge = window.NativePlayerComponent as any;
            if (intentOfTrackList(p)) bridge?.requestPlayOnLoad?.();
            const pick = pickOf(p);
            if (pick) bridge?.actOnQueue?.(pick);
        });
        // A move reaches either rail: TIDAL's saga puts it for the player's Next and Previous, and
        // this page's own advance dispatches it. Read before the queue moves.
        for (const [action, act] of [["playQueue/MOVE_NEXT", "next"], ["playQueue/MOVE_PREVIOUS", "previous"]] as const) {
            const onMove = () => {
                try {
                    const { store } = require("../plugins/lib/src/redux/store");
                    // Shaka's reset sends Rust nothing: the track left would play on if the next fails.
                    // Read after the reducers: a move at an end of the queue may change nothing.
                    if (isSelfLoad() && !clipActive()) {
                        const current = () => store.getState()?.playQueue?.elements?.[store.getState().playQueue.currentIndex]?.mediaItemId;
                        const left = current();
                        queueMicrotask(() => { if (current() !== left) sendIpc("player.pause_own"); });
                    }
                    const move = moveOf(act, store.getState()?.playQueue);
                    if (move) (window.NativePlayerComponent as any)?.actOnQueue?.(move);
                } catch (_) {}
            };
            add(action, onMove);
            add(action, onMove, bridgeHooks.put);
        }
        // TIDAL's `setNext`. A next the SDK serves from Shaka (or a video) leaves the track its native player
        // staged in Rust, which plays when the current one ends. The SDK's own unset, called ahead of
        // the new next (put again once it has settled), makes it unload that preload (its `cancelPreload`
        // reaches Rust) before it acts on the new next, with no `Bat` saga whose PRELOAD_SUCCESS would
        // release `Wat`'s fallback. Both rails: TIDAL's saga puts it for the queue's next, a component
        // dispatches it for the row under the pointer.
        const onPreloadItem = unloadBeforeNext(
            () => window.NativePlayerComponent as any,
            sdkPlayer,
            () => require("../plugins/lib/src/redux/store").store.__lunaRawDispatch,
        );
        void startSdkPlayer();
        watchCodecState();
        add(PRELOAD_ITEM, onPreloadItem);
        add(PRELOAD_ITEM, onPreloadItem, bridgeHooks.put);
        add("playbackControls/SEEK", (time: number) => {
            if (clipActive()) return;
            networkRetry.stays();
            // The bar names the refused track, and Rust's is the one the refusal left behind.
            if (refusalStands()) return;
            sendIpc("player.seek", time);
            _forceTimeDispatch = true;
        });
    }

    // A device TIDAL switches to while shaka is its active player never reaches the delegate.
    followCommittedOutput(store);
    // A volume set here while TIDAL's player holds no stream (nothing played yet, the queue ended).
    followCommittedVolume(store);
    // TIDAL's "Normalize volume": Rust applies each track's factor under the mode set here.
    followNormalization(store, (mode) => sendIpc("player.normalization", mode));

    // Loader first: its overrides must be in place before anything can reach the core.
    const { loadRegistry, exposeLoaderApi } = require("./plugins/loader");
    // Pinned: it is the second link of the chain a plugin's `@luna/lib` import is lowered to
    // (`luna.core.modules["__lunaLibFor"]`), and the accessor in front of it only forwards
    // here. Left writable, replacing THIS slot bypassed the pin on `__lunaLibFor` entirely.
    // `@luna/lib` below stays an ordinary slot: it is a core-plugin name, and `LunaPlugin`
    // writes and deletes it.
    defineHostModule("@luna/core", LunaCore);
    modules["@luna/lib"] = LunaLib;
    // The per-plugin copy of the lib. `src/plugins/transpile.rs` lowers a plugin's `@luna/lib`
    // import to a call on this, passing the capability that plugin's wrapper holds, so the calls
    // acting on the caller's identity travel with one. The shared object above cannot: every
    // plugin reaches it, and an identity in there would belong to whoever asked first.
    //
    // A snapshot rather than a proxy, `LunaLib`'s exports being fixed at build time. The pair
    // `invoke`/`send` carries the capability; the registrars wrap each listener for the plugin
    // url `pid`, whose card shows what its listeners throw. `pid` picks a card, it grants nothing.
    //
    // Pinned, because it is called with the CALLER's capability: a plugin that replaced this
    // factory would be handed the identity of every plugin importing `@luna/lib` after it, and
    // could act as any of them on `plugin.storage.*`, `plugin.fetch` and
    // `__Luna.registerNative`. Installed before `jsrt.load_plugins`, when no plugin has run yet.
    // One copy per plugin and load: two imports of one plugin share its classes and wrappers.
    const libCopies = new Map<unknown, { cap: string; lib: unknown }>();
    defineHostModule("__lunaLibFor", (cap: string, pid: string) => {
        const kept = libCopies.get(pid);
        if (kept !== undefined && kept.cap === cap) return kept.lib;
        const owned = withOwnedListeners(LunaLib, (registrar, err) => {
            const owner = typeof pid === "string" ? HostPlugin.getByUrl(pid) : undefined;
            if (owner) owner.reportListenerError(registrar, err);
            else console.error(`[@luna/lib] Listener error in ${registrar}:`, err);
        });
        const lib = {
            ...owned,
            ipcRenderer: {
                ...owned.ipcRenderer,
                invoke: (channel: string, ...args: any[]) => invokeIpcAs(cap, channel, ...args),
                send: (channel: string, ...args: any[]) => sendIpcAs(cap, channel, ...args),
            },
        };
        libCopies.set(pid, { cap, lib });
        return lib;
    });
    modules["@inrixia/helpers"] = InrixiaHelpers;
    modules["@luna/lib.native"] = {
        ...LibNative,
        clipboardWriteText: (text: string) => invokeIpc("__Luna.clipboardWriteText", text),
        openExternal: (url: string) => invokeIpc("__Luna.openExternal", url),
        showMessageBox: (options: any) => invokeIpc("__Luna.showMessageBox", options),
        showErrorBox: (title: string, content: string) => invokeIpc("__Luna.showErrorBox", title, content),
        showOpenDialog: (options: any) => invokeIpc("__Luna.showOpenDialog", options),
        showSaveDialog: (options: any) => invokeIpc("__Luna.showSaveDialog", options),
    };

    // Before `@luna/ui`, whose Store cards read the registry as they appear.
    await loadRegistry();

    // Served from the Rust binary (luna_modules.rs) at /__luna__/*.mjs, not inlined. Absolute URL
    // because the injected bundle's base is about:blank; in a var for esbuild to leave it a runtime
    // import; loaded after the module registry above, which these resolve their deps through.
    try {
        const uiUrl = `${location.origin}/__luna__/ui.mjs`;
        const uiMod = await import(/* @vite-ignore */ uiUrl);
        modules["@luna/ui"] = uiMod;
        LunaPlugin.corePlugins.add("@luna/ui");
        console.log("[luna] @luna/ui core plugin loaded");
    } catch (e) {
        console.error("[luna] Failed to load @luna/ui:", e);
    }

    // Load user plugins - Rust does dedup + multi-pass + reconciliation, then responds
    await invokeIpc("jsrt.load_plugins");

    // After the user plugins; before exposeLoaderApi, which reads each
    // core module's Settings once.
    try {
        const devUrl = `${location.origin}/__luna__/dev.mjs`;
        const devMod = await import(/* @vite-ignore */ devUrl);
        modules["@luna/dev"] = devMod;
        LunaPlugin.corePlugins.add("@luna/dev");
        console.log("[luna] @luna/dev core plugin loaded");
    } catch (e) {
        console.error("[luna] Failed to load @luna/dev:", e);
    }

    // Bring the registry to what the startup pass left, and expose the management API.
    exposeLoaderApi();
    console.log("[luna] Plugin execution delegated to Rust plugin manager");
};

setTimeout(init, 0);
