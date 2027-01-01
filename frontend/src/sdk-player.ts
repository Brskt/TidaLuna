// The player SDK's API and session singleton, captured by the Rust filter from the instance TIDAL
// runs on (`module_capture/mod.rs`) and found by shape. The API unloads the native player's preload
// without TIDAL's `Bat` saga, whose `put(PRELOAD_SUCCESS)` also releases the fallback `Wat` keeps.

export type SdkPlayer = { setNext(product?: unknown): Promise<unknown> };

// The module id the Rust filter captures it under (`SDK_PLAYER_API`, `module_capture/mod.rs`).
export const SDK_PLAYER_API = "@tidal-music/player";

const isSdkPlayer = (o: unknown): o is SdkPlayer => {
	const api = o as Record<string, unknown> | null;
	return typeof api === "object" && api !== null && ["setNext", "load", "reset", "setEventSender"].every((k) => typeof api[k] === "function");
};

type Host = Record<string, unknown> | undefined;
const capturedHost = (): Host => (globalThis as { __lunaHostModules?: Record<string, unknown> }).__lunaHostModules;

const findCaptured = <T>(host: Host, is: (o: unknown) => o is T): T | null => {
	const captured = host?.[SDK_PLAYER_API];
	if (typeof captured !== "object" || captured === null) return null;
	return Object.values(captured).find(is) ?? null;
};

export const findSdkPlayer = (host: Host = capturedHost()): SdkPlayer | null => findCaptured(host, isSdkPlayer);

// The SDK's session singleton, exported by the same chunk: `activePlayer` is the player it hands a
// device change to, undefined after its reset. Matched by its fields and getters, whose names the
// minifier keeps.
type SdkSession = { activePlayer?: { name?: unknown; updateDeviceMode?: unknown } };

// Taken before any plugin loads.
const hasOwn = Object.hasOwn;

// Its two fields are own properties: `in` alone would also read names a plugin left on
// Object.prototype, and take any export for the session. The getter can live on the prototype.
const isSdkSession = (o: unknown): o is SdkSession =>
	typeof o === "object" && o !== null && hasOwn(o, "activePlayer") && hasOwn(o, "preloadPlayer") && "preloadedMediaProduct" in o;

/**
 * Whether the SDK's active player is its native one, by TIDAL's own test (`name === "nativePlayer"`),
 * or null while the session is not captured. Read live: TIDAL switches players in its own sagas.
 */
export const sdkNativeActive = (host: Host = capturedHost()): boolean | null => {
	const session = findCaptured(host, isSdkSession);
	return session === null ? null : session.activePlayer?.name === "nativePlayer";
};

/** The SDK's active player while that is its native one. */
export const sdkNativePlayer = (host: Host = capturedHost()): SdkSession["activePlayer"] | null => {
	const player = findCaptured(host, isSdkSession)?.activePlayer;
	return player?.name === "nativePlayer" ? player : null;
};

type NativeSdkPlayer = {
	currentStreamingSessionId?: unknown;
	startAssetPosition?: number;
	playbackState?: unknown;
	hasStarted(): boolean;
	seek(time: number): Promise<void>;
};

const seeksAhead = new WeakSet<object>();
let saidSeeksHeld = false;

/**
 * Sends at once the seeks the SDK's native player would hold until a later `active`, all replayed then:
 * it holds them while its own `play()` has not run on the load, as under a cast or for a restored
 * track. A seek `send` refuses is left to the SDK.
 */
export function sendSeeksAhead(send: (time: number) => boolean, askedToPlay: () => boolean, host: Host = capturedHost()): void {
	const active = findCaptured(host, isSdkSession)?.activePlayer;
	const player = active as unknown as NativeSdkPlayer | undefined;
	if (active?.name !== "nativePlayer" || typeof player?.hasStarted !== "function" || typeof player.seek !== "function") {
		if (!saidSeeksHeld) console.warn("[luna:sdk-player] the SDK's native player was not found: a seek made while paused can wait for the next play");
		saidSeeksHeld = true;
		return;
	}
	if (seeksAhead.has(player)) return;
	seeksAhead.add(player);
	const seek = player.seek;
	// The session a seek was sent ahead for, and the one whose load() has asked for its start position.
	let moved: unknown;
	let opened: unknown;
	player.seek = function (this: NativeSdkPlayer, time: number) {
		const session = this.currentStreamingSessionId;
		// Its load() asks for its start position as the first `active` lands. That request is older than
		// any seek sent ahead: dropped after one, and at a play neither the SDK nor this page asked for.
		if (opened !== session && this.startAssetPosition && time === this.startAssetPosition && this.playbackState === "PLAYING") {
			opened = session;
			if (moved === session || !(this.hasStarted() || askedToPlay())) return Promise.resolve();
		}
		if (session === undefined || this.hasStarted() || !send(time)) return seek.call(this, time);
		moved = session;
		return Promise.resolve();
	};
}

let sdk: SdkPlayer | null = null;

/** The SDK's API, looked for again until it is found (a chunk can evaluate after the first look). */
export const sdkPlayer = (): SdkPlayer | null => (sdk ??= findSdkPlayer());

/**
 * Looks for the SDK's API from `init`, after TIDAL's app is mounted and its chunks evaluated.
 * A miss is said once; `sdkPlayer()` keeps looking, and the callers go without until it is found.
 */
export function startSdkPlayer(find: () => SdkPlayer | null = findSdkPlayer): void {
	sdk = find();
	if (sdk === null) console.warn("[luna:sdk-player] the SDK's API was not captured: a next left behind by a change of player is not unloaded");
}
