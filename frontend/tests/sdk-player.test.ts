// How the page finds the player SDK's API (`src/sdk-player.ts`): among the exports the Rust filter captured
// from the chunk that defines it, by the shape of what they are, as the minified name of the export changes
// with every build.

import { afterEach, beforeEach, expect, test } from "bun:test";
import { SDK_PLAYER_API, findSdkPlayer, sdkNativeActive, sdkPlayer, sendSeeksAhead, startSdkPlayer } from "../src/sdk-player";

const api = () => ({
	setNext: () => Promise.resolve(),
	load: () => Promise.resolve(),
	reset: () => Promise.resolve(),
	setEventSender: () => {},
});

const quiet = <T>(run: () => T): { result: T; warned: unknown[][] } => {
	const warned: unknown[][] = [];
	const original = console.warn;
	console.warn = (...args: unknown[]) => void warned.push(args);
	try {
		return { result: run(), warned };
	} finally {
		console.warn = original;
	}
};

const host = (globalThis as { __lunaHostModules?: Record<string, unknown> });
let before: Record<string, unknown> | undefined;
beforeEach(() => {
	before = host.__lunaHostModules;
	host.__lunaHostModules = {};
});
afterEach(() => {
	host.__lunaHostModules = before;
	quiet(() => startSdkPlayer(() => null));
});

test("the SDK's API is the captured export that carries its functions, whatever its name", () => {
	const sdk = api();

	expect(findSdkPlayer({ [SDK_PLAYER_API]: { F: () => {}, w: sdk, x: { setNext: () => {} }, y: 4 } })).toBe(sdk as any);
});

test("an export with some of the functions is not the SDK's API", () => {
	expect(findSdkPlayer({ [SDK_PLAYER_API]: { a: { setNext: () => {}, load: () => {} }, b: { reset: () => {} }, c: null } })).toBeNull();
});

test("the API is looked for again until it is found, then kept", () => {
	quiet(() => startSdkPlayer());
	expect(sdkPlayer()).toBeNull();

	const sdk = api();
	host.__lunaHostModules = { [SDK_PLAYER_API]: { w: sdk } };
	expect(sdkPlayer()).toBe(sdk as any);

	host.__lunaHostModules = {};
	expect(sdkPlayer()).toBe(sdk as any);
});

test("names a plugin leaves on Object.prototype do not make another export the SDK's session", () => {
	const session = {
		activePlayer: { name: "shakaPlayer" },
		preloadPlayer: undefined,
		get preloadedMediaProduct() {
			return undefined;
		},
	};
	const names = ["activePlayer", "preloadPlayer", "preloadedMediaProduct"];
	for (const name of names) Object.defineProperty(Object.prototype, name, { value: { name: "nativePlayer" }, configurable: true });
	try {
		expect(sdkNativeActive({ [SDK_PLAYER_API]: { a: {}, ct: session } })).toBe(false);
	} finally {
		for (const name of names) delete (Object.prototype as Record<string, unknown>)[name];
	}
});

/** The SDK's native player on a load that opens at 30, with the seeks sent ahead and those left to it. */
const nativePlayer = (askedToPlay: boolean) => {
	const held: number[] = [];
	const sent: number[] = [];
	const player = {
		name: "nativePlayer",
		currentStreamingSessionId: "s1",
		startAssetPosition: 30,
		playbackState: "NOT_PLAYING",
		started: false,
		hasStarted() {
			return this.started;
		},
		async seek(time: number) {
			held.push(time);
		},
	};
	const session = { activePlayer: player, preloadPlayer: undefined, preloadedMediaProduct: undefined };
	sendSeeksAhead((time) => sent.push(time) > 0, () => askedToPlay, { [SDK_PLAYER_API]: { ct: session } });
	return { player, sent, held };
};

// Held by the SDK, a seek made on this PC during a paused cast lands at the next play, over a later one made on the phone.
test("a seek the SDK would hold is sent at once, and none is left to replay", async () => {
	const { player, sent, held } = nativePlayer(false);

	await player.seek(175);
	player.playbackState = "PLAYING";
	// The start position load() was still holding, asked as a play made on the phone lands.
	await player.seek(30);
	expect([sent, held]).toEqual([[175], []]);

	// Asked once: the same position is the listener's from then on.
	player.started = true;
	await player.seek(30);
	expect([sent, held]).toEqual([[175], [30]]);

	// Never clicked, a load played from the phone drops its start position too.
	player.currentStreamingSessionId = "s2";
	player.started = false;
	await player.seek(30);
	expect([sent, held]).toEqual([[175], [30]]);
});

// The two ways to lose a position without a word: a click overwritten by the load's ask, a restore dropped.
test("the start position of a load goes out at a play this page asked for, unless a seek went ahead", async () => {
	const { player, sent } = nativePlayer(true);

	// Before the load is playing, the start position is the listener's own seek.
	await player.seek(30);
	await player.seek(175);
	player.playbackState = "PLAYING";
	await player.seek(30);
	expect(sent).toEqual([30, 175]);

	player.currentStreamingSessionId = "s2";
	await player.seek(30);
	expect(sent).toEqual([30, 175, 30]);
});
