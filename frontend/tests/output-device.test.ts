// Tests for `src/output-device.ts`.
//
// The store below is shaped like TIDAL's `player` slice, `availableDevices` being the SDK's
// `OutputDevice`s as `SET_AVAILABLE_DEVICES` clones them. A `commit` of a device stands for
// `player/SET_ACTIVE_DEVICE_SUCCESS`, the action the SDK commits a switch with.

import { afterEach, beforeEach, expect, test } from "bun:test";
import type { SentIpc } from "./setup";

const { confirmHeldMode, followCommittedOutput, SDK_OUTPUT_DEVICES } = await import("../src/output-device");
const { createNativePlayerComponent } = await import("../src/controllers/player");
const { SDK_PLAYER_API } = await import("../src/sdk-player");

const sent: SentIpc[] = (globalThis as any).__LUNAR_TEST_IPC__;
const deviceSets = () => sent.filter((s) => s.channel === "player.devices.set").map((s) => s.args);
const W = window as any;

const devices = [
	{ id: "default", name: "System Default", nativeDeviceId: "default", webDeviceId: "default" },
	{ id: "guid-a", name: "Speakers (A)", nativeDeviceId: "Speakers (A)", webDeviceId: "web-a" },
	{ id: "guid-b", name: "Headphones (B)", nativeDeviceId: "Headphones (B)", webDeviceId: "web-b" },
	// Listed by Chromium only: `mergeDevices` found no Rust device of that name.
	{ id: "guid-c", name: "Monitor (C)", webDeviceId: "web-c" },
];

function fakeStore(activeDeviceId: string) {
	let state = { player: { activeDeviceId, activeDeviceMode: "shared", availableDevices: devices } };
	const listeners = new Set<() => void>();
	return {
		getState: () => state,
		subscribe(cb: () => void) {
			listeners.add(cb);
			return () => listeners.delete(cb);
		},
		// A reducer ran: the new `player` slice, or the same one for an unrelated action.
		commit(player: Partial<typeof state.player> = {}) {
			state = { player: { ...state.player, ...player } };
			for (const cb of listeners) cb();
		},
	};
}

let unsubscribe: (() => void) | undefined;
function follow(store: ReturnType<typeof fakeStore>) {
	unsubscribe = followCommittedOutput(store);
}

// The SDK's session singleton as the Rust filter captures it: fields and getters only.
const session = {
	activePlayer: undefined as { name: string } | undefined,
	preloadPlayer: undefined,
	get preloadedMediaProduct() {
		return undefined;
	},
};
const activePlayer = (name: string) => {
	session.activePlayer = { name };
};

beforeEach(() => {
	sent.length = 0;
	W.__TIDALUNAR_ASIO__ = false;
	W.__lunaHostModules = { [SDK_PLAYER_API]: { ct: session } };
	activePlayer("shakaPlayer");
});

afterEach(() => {
	unsubscribe?.();
	unsubscribe = undefined;
	delete W.__lunaHostModules;
});

test("a device or exclusive mode TIDAL commits during a self-loaded track reaches Rust", () => {
	for (const [what, initial, commit, expected] of [
		["a device TIDAL switches to", "guid-a", { activeDeviceId: "guid-b", activeDeviceMode: "shared" }, [["Headphones (B)", "shared"]]],
		["an exclusive mode on a chosen device", "guid-b", { activeDeviceMode: "exclusive" }, [["Headphones (B)", "exclusive"]]],
		["an exclusive mode on the system default, which reaches Rust shared", "guid-a", { activeDeviceId: "default", activeDeviceMode: "exclusive" }, [["auto", "shared"]]],
	] as const) {
		sent.length = 0;
		const store = fakeStore(initial);
		follow(store);
		store.commit(commit);
		expect(deviceSets(), what).toEqual(expected);
		unsubscribe?.();
	}
});

test("ASIO stays on across a device switch", () => {
	W.__TIDALUNAR_ASIO__ = true;
	const store = fakeStore("guid-a");
	follow(store);
	store.commit({ activeDeviceId: "guid-b" });
	expect(deviceSets()).toEqual([["Headphones (B)", "asio"]]);
});

test("a commit that names no device Rust knows, or changes nothing, sends Rust nothing", () => {
	for (const [what, initial, commits] of [
		["a device only Chromium lists", "guid-a", [{ activeDeviceId: "guid-c" }]],
		["the device at install and every unrelated action", "guid-b", [{}, {}, {}, {}, {}]],
	] as const) {
		sent.length = 0;
		const store = fakeStore(initial);
		follow(store);
		for (const commit of commits) store.commit(commit);
		expect(deviceSets(), what).toEqual([]);
		unsubscribe?.();
	}
});

test("a native track is left to the delegate", () => {
	activePlayer("nativePlayer");
	const store = fakeStore("guid-a");
	follow(store);
	store.commit({ activeDeviceId: "guid-b" });
	expect(deviceSets()).toEqual([]);
	activePlayer("shakaPlayer");
	store.commit();
	expect(deviceSets()).toEqual([]);
});

test("an uncaptured SDK session lets the follower speak", () => {
	delete W.__lunaHostModules;
	const store = fakeStore("guid-a");
	follow(store);
	store.commit({ activeDeviceId: "guid-b" });
	expect(deviceSets()).toEqual([["Headphones (B)", "shared"]]);
});

test("the delegate and a committed switch send Rust the same thing", () => {
	// Rust's no-op for a re-assert of its open device compares these ids and modes.
	const player = createNativePlayerComponent().Player();
	player.selectDevice({ id: "Headphones (B)", name: "Headphones (B)", controllableVolume: true }, "shared");
	const store = fakeStore("guid-a");
	follow(store);
	store.commit({ activeDeviceId: "guid-b" });
	expect(deviceSets()).toHaveLength(2);
	const [fromDelegate, fromStore] = deviceSets();
	expect(fromStore).toEqual(fromDelegate);
});

test("a mode the SDK already holds is confirmed only when TIDAL's switch shows another one", () => {
	for (const [what, held, shown, asked, player, confirmed] of [
		["exclusive asked again after its device came back", "exclusive", "shared", "exclusive", "nativePlayer", 1],
		["a mode the switch already shows", "exclusive", "exclusive", "exclusive", "nativePlayer", 0],
		["a new mode, which the SDK confirms itself", "shared", "shared", "exclusive", "nativePlayer", 0],
		["no native player to hand the mode to", "exclusive", "shared", "exclusive", "shakaPlayer", 0],
	] as const) {
		let confirmations = 0;
		// The SDK's accessor: a mode it already holds is dropped.
		class OutputDevices {
			#mode: string = held;
			get deviceMode() {
				return this.#mode;
			}
			set deviceMode(mode: string) {
				if (mode !== this.#mode) this.#mode = mode;
			}
		}
		const outputDevices = new OutputDevices();
		W.__lunaHostModules[SDK_OUTPUT_DEVICES] = { outputDevices };
		session.activePlayer = { name: player, updateDeviceMode: () => void confirmations++ } as typeof session.activePlayer;
		confirmHeldMode(() => shown);
		outputDevices.deviceMode = asked;
		expect(confirmations, what).toBe(confirmed);
		expect(outputDevices.deviceMode, what).toBe(asked);
	}
});

test("exclusive still wins over ASIO on the delegate", () => {
	W.__TIDALUNAR_ASIO__ = true;
	const player = createNativePlayerComponent().Player();
	player.selectDevice({ id: "Headphones (B)", name: "Headphones (B)", controllableVolume: true }, "exclusive");
	expect(deviceSets()).toEqual([["Headphones (B)", "exclusive"]]);
	expect(W.__TIDALUNAR_ASIO__).toBe(false);
	expect(sent.filter((s) => s.channel === "settings.asio").map((s) => s.args)).toEqual([[false]]);
});
