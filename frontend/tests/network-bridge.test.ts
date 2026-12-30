// Tests what `src/index.ts` wires for the retry of a track that could not start offline, and that no
// Play is heard as the track before it.

import { beforeEach, expect, mock, test } from "bun:test";
import { bootStubs, initSettled } from "./helpers/boot-stubs";
import type { SentIpc } from "./setup";

type Action = { type: string; payload?: any };

const { bridgeHooks } = await import("../render/src/exposeTidalInternals.patchAction");
const run = (rail: "dispatch" | "put", action: Action) =>
	[...(bridgeHooks[rail][action.type] ?? [])].map((cb) => cb(action.payload, action.type)).includes(true);
let dispatched: Action[] = [];
const state: any = {};
mock.module("../plugins/lib/src/redux/store", () => ({
	store: {
		getState: () => state,
		dispatch: (a: Action) => {
			if (run("dispatch", a)) return;
			dispatched.push(a);
			if (a.type === "playQueue/SET_CURRENT_INDEX") state.playQueue.currentIndex = a.payload;
			if (a.type === "playbackControls/SET_PLAYBACK_STATE") state.playbackControls.playbackState = a.payload;
		},
		subscribe: () => () => {},
	},
}));
mock.module("../render/src/modules", () => ({ storeReady: Promise.resolve() }));
bootStubs();

await import("../src/index");
const proxy = await import("../src/audio-proxy");
const { createPlaybackController } = await import("../src/controllers/playback");
const { nameStream } = await import("./helpers/sdk-answer");
const { showCast } = await import("../src/connect/cast-indicator");
await initSettled();

const sent: SentIpc[] = (globalThis as any).__LUNAR_TEST_IPC__;
const channels = () => sent.map((s) => s.channel);
const push = (events: unknown[]) => (window as any).__TIDALUNAR_PLAYER_PUSH__(events);
const networkReturns = () => push([{ t: "medianetworklink", v: { online: true, notice: false } }]);
const types = () => dispatched.map((a) => a.type);
const turn = () => new Promise<void>((resolve) => setTimeout(resolve, 0));
const noAnswer = { type: "player/ERROR", payload: { errorId: "PENetwork", errorCode: "NPBI0" } };

beforeEach(() => {
	sent.length = 0;
	dispatched = [];
	proxy.setSelfLoad(false);
	Object.assign(state, {
		playQueue: { currentIndex: 0, elements: [{ uid: "a", mediaItemId: 1, context: {} }] },
		playbackControls: { playbackState: "STALLED", desiredPlaybackState: "PLAYING", mediaProduct: { productId: "1", referenceId: "r1" } },
	});
});

test("a failed load is retried at the return, and the Play before it is not sent to Rust's old track", () => {
	run("put", noAnswer);
	expect(channels()).toEqual(["player.network_failed"]);

	networkReturns();
	expect(types().filter((t) => t === "playQueue/MOVE_TO")).toHaveLength(1);

	run("put", noAnswer);
	dispatched = [];
	expect(run("dispatch", { type: "playbackControls/PLAY" })).toBe(true);
	expect(types()).toContain("playQueue/MOVE_TO");
	expect(channels()).not.toContain("player.play");
});

test("a load Rust got no answer for is retried like TIDAL's own, until Rust holds a track", () => {
	const noConnection = { t: "mediaerror", v: { error: "request failed", errorCode: "no_connection" } };
	push([noConnection]);

	expect(types()).toEqual(["player/ERROR", "playbackControls/SET_PLAYBACK_STATE"]);
	expect(channels()).toEqual(["player.network_failed"]);
	networkReturns();
	expect(types()).toContain("playQueue/MOVE_TO");

	push([noConnection]);
	push([{ t: "duration", v: 200, seq: 9, product: "1" }]);
	dispatched = [];
	networkReturns();
	expect(types()).not.toContain("playQueue/MOVE_TO");
});

test("the track before one that failed is paused in Rust whenever it can still be heard", () => {
	state.playQueue.elements = [{ uid: "b", mediaItemId: 2, context: {} }];
	for (const [last, paused] of [["active", true], ["idle", true], ["paused", false]] as const) {
		push([{ t: "duration", v: 200, seq: 10, product: "1" }, { t: "state", v: last, seq: 10 }]);
		sent.length = 0;
		push([{ t: "mediaerror", v: { error: "request failed", errorCode: "no_connection", productId: "2" } }]);

		expect(channels().includes("player.pause_own"), last).toBe(paused);
	}
});

// The error of a pick the listener left arrives while the SDK's own player loads the next one.
test("a late error of the SDK's pauses Rust only under a track this page loaded", () => {
	state.playQueue.elements = [{ uid: "c", mediaItemId: 3, context: {} }];
	for (const selfLoad of [true, false]) {
		proxy.setSelfLoad(selfLoad);
		push([{ t: "duration", v: 200, seq: 11, product: "1" }, { t: "state", v: "active", seq: 11 }]);
		state.playbackControls.playbackState = "STALLED";
		sent.length = 0;
		run("put", noAnswer);

		expect(channels().includes("player.pause_own"), `self-loaded: ${selfLoad}`).toBe(selfLoad);
	}
});

test("a retry never announces the track before the one that failed", () => {
	const controller = createPlaybackController();
	controller.setCurrentMediaItem({ productId: "1", type: "video" });
	controller.setCurrentMediaItem({ productId: "2", type: "track" });
	sent.length = 0;
	controller.replaySelfLoad("3");

	expect(channels()).toEqual([]);
});

test("a self-loaded track the listener leaves is paused in Rust: shaka's reset says nothing", async () => {
	proxy.setSelfLoad(true);
	state.playQueue.elements.push({ uid: "b", mediaItemId: 2, context: {} });
	run("put", { type: "playQueue/MOVE_NEXT" });
	// What the reducer does, after the hook.
	state.playQueue.currentIndex = 1;
	await turn();

	expect(channels()).toEqual(["player.pause_own"]);
});

// TIDAL's delegate sends with the `dispatch` of before this page's hooks, and would only ask the SDK
// to resume a track it never loaded.
test("a transport key's Play asks again for the track that failed, as the on-screen button does", () => {
	createPlaybackController().registerDelegate({});
	(window as any).__TL_PLAYING__ = false;
	run("put", noAnswer);
	state.playbackControls.desiredPlaybackState = "NOT_PLAYING";
	(window as any).__TL_PLAY_PAUSE__();

	expect(types()).toContain("playQueue/MOVE_TO");
});

// TIDAL's PLAY saga waits for the pick by itself. Rust would play the track before it, under its name.
test("a Play while TIDAL's pick is loading does not resume the track before it", () => {
	const played = (prefilled: boolean, productId: string) => {
		run("dispatch", { type: "playbackControls/PAUSE" });
		Object.assign(state.playbackControls, { prefilled, mediaProduct: { productId } });
		sent.length = 0;
		run("dispatch", { type: "playbackControls/PLAY" });
		return channels().includes("player.play");
	};
	push([{ t: "duration", v: 200, seq: 13, product: "1" }]);
	expect(played(true, "2"), "the pick").toBe(false);
	expect(played(true, "1"), "the same track picked again").toBe(true);
	// A track whose stream names another product than the screen's.
	expect(played(false, "2"), "once arrived").toBe(true);
});

test("a dry self-loaded track waits on its element, which is no pause", async () => {
	proxy.proxyReset();
	proxy.setSelfLoad(true);
	const el = document.createElement("audio");
	el.src = `data:application/dash+xml;base64,${btoa("x")}`;
	await turn();
	const seen: string[] = [];
	for (const type of ["waiting", "pause"]) el.addEventListener(type, () => seen.push(type));

	proxy.proxySetPlaying(true);
	push([{ t: "state", v: "idle", seq: 1 }]);
	expect(seen).toEqual(["waiting"]);
	proxy.proxyReset();
});

// Rust leaves a finished track for its staged next before TIDAL's queue does.
test("a next that cannot start takes the queue with it, and the finished track is not played again", async () => {
	await nameStream("https://cdn/next", "2");
	(window as any).NativePlayerComponent.Player().preload("https://cdn/next", "flac");
	state.playQueue.elements.push({ uid: "b", mediaItemId: 2, context: {} });
	state.playbackControls.playbackState = "PLAYING";
	push([{ t: "state", v: "completed", seq: 20 }]);
	push([{ t: "mediaerror", v: { error: "request failed", errorCode: "no_connection", productId: "2" } }]);
	networkReturns();

	expect(dispatched.filter((a) => a.type.startsWith("playQueue/")).map((a) => [a.type, a.payload])).toEqual([
		["playQueue/SET_CURRENT_INDEX", 1],
		["playQueue/MOVE_TO", 1],
	]);
});

// A phone can stay connected while this PC plays its own music. Only a cast's state says the player is its.
test("a connected phone leaves this PC its retry until it casts", () => {
	const store = { getState: () => state, dispatch: () => {} };
	showCast(store, { id: 1, name: "Phone", device: null });
	for (const cast of [false, true]) {
		dispatched = [];
		push([{ t: "state", v: "paused", seq: 30, cast }]);
		state.playbackControls.playbackState = "STALLED";
		run("put", noAnswer);
		networkReturns();

		expect(types().includes("playQueue/MOVE_TO"), `casting: ${cast}`).toBe(!cast);
	}
	showCast(store, null);
});
