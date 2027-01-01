import { sendIpc } from "./ipc";
import { sdkNativeActive, sdkNativePlayer } from "./sdk-player";
import { type CommittedOutput, committedOutput } from "../plugins/lib/src/redux/committedOutput";

// The output device Rust plays on, whichever player TIDAL's SDK made active. TIDAL hands a device
// choice to its active player only (`set activeDevice` -> `updateOutputDevice()`): the delegate's
// `selectDevice` on a native track, shaka's `setSinkId` for a self-loaded track or a clip, which
// Rust never hears. Both commit the device to the store once applied (`player.activeDeviceId`,
// mode reset to shared); the follower below sends Rust that commit.

export type DeviceMode = "shared" | "exclusive";

const W = window as any;

// ASIO has no TIDAL device mode and survives a "shared" re-assert (a track change). An explicit
// "exclusive" is the user switching modes: it clears the flag, the two being exclusive of each
// other.
export function selectDevice(id: string, mode: DeviceMode): void {
	let effective: string;
	if (mode === "exclusive") {
		if (W.__TIDALUNAR_ASIO__ === true) {
			W.__TIDALUNAR_ASIO__ = false;
			sendIpc("settings.asio", false);
		}
		effective = "exclusive";
	} else {
		effective = W.__TIDALUNAR_ASIO__ === true ? "asio" : "shared";
	}
	sendIpc("player.devices.set", id, effective);
}

// The module id the Rust filter captures the SDK's `output-devices-*` chunk under
// (`module_capture/mod.rs`): its one export is the `outputDevices` singleton the SDK decides from.
export const SDK_OUTPUT_DEVICES = "@tidal-music/player/output-devices";

let warnedUncaptured = false;

// The device the SDK still holds when it asks its native player for the system device, or null
// when that is the system device. `updateOutputDevice` asks only while the default is active;
// `abandon()` asks on every hand-off to shaka in exclusive mode, whatever the device, to release
// the lock. A held non-default device is therefore that release. The store cannot tell: on a
// System Default pick it still names the old device until the SDK confirms the switch.
export function deviceReleasedToShaka(): string | null {
	const sdk = W.__lunaHostModules?.[SDK_OUTPUT_DEVICES]?.outputDevices;
	if (!sdk) {
		if (!warnedUncaptured) {
			warnedUncaptured = true;
			console.warn("[luna] SDK outputDevices not captured: a hand-off to shaka moves playback onto the default device");
		}
		return null;
	}
	const held: unknown = sdk.activeDevice?.nativeDeviceId;
	return typeof held === "string" && held !== "default" ? held : null;
}

let warnedUnconfirmed = false;

// TIDAL asks for a mode, then waits for the SDK to confirm it. The SDK drops in silence a mode it
// already holds: after a device that went and came back, it holds exclusive while TIDAL's switch
// (`shown`) is off, and no click on that switch does anything until the next play. The held mode is
// confirmed here, by the SDK's own method, which also hands it to Rust again.
export function confirmHeldMode(shown: () => unknown): void {
	const devices = W.__lunaHostModules?.[SDK_OUTPUT_DEVICES]?.outputDevices;
	const mode = devices && Object.getOwnPropertyDescriptor(Object.getPrototypeOf(devices), "deviceMode");
	const get = mode?.get;
	const set = mode?.set;
	if (!get || !set) {
		if (!warnedUnconfirmed) console.warn("[luna] SDK deviceMode not found: TIDAL's exclusive switch can stay off after its device comes back");
		warnedUnconfirmed = true;
		return;
	}
	Object.defineProperty(devices, "deviceMode", {
		configurable: true,
		get,
		set(asked: unknown) {
			const held = get.call(this) === asked;
			set.call(this, asked);
			if (!held || shown() === asked) return;
			const player = sdkNativePlayer();
			if (typeof player?.updateDeviceMode === "function") player.updateDeviceMode();
		},
	});
}

// The Chromium sink of the device chosen in the app, for a clip Chromium plays itself: TIDAL's store
// pairs each device with a `webDeviceId`. Null when the active device names none.
export function clipSinkId(state: any): string | null {
	const player = state?.player;
	const devices: unknown = player?.availableDevices;
	if (!Array.isArray(devices)) return null;
	const sink: unknown = devices.find((d) => d?.id === player.activeDeviceId)?.webDeviceId;
	return typeof sink === "string" && sink !== "" ? sink : null;
}

const keyOf = (out: CommittedOutput | null) => (out ? `${out.mode}:${out.id}` : null);

let warnedSessionUncaptured = false;

// The delegate hears a device change only while the SDK's native player is active. With the
// session uncaptured the follower speaks anyway: a duplicate of the delegate's ends on the right
// mode, whereas silence would leave Rust on the old device.
const delegateSilent = (): boolean => {
	const native = sdkNativeActive();
	if (native !== null) return !native;
	if (!warnedSessionUncaptured) {
		warnedSessionUncaptured = true;
		console.warn("[luna] SDK session not captured: a device change on a native track may reach Rust twice");
	}
	return true;
};

// Sends Rust each change of the committed device made while the SDK's active player is not its
// native one: a self-loaded track or a clip, which Shaka plays.
//
// Its mode comes from the store too: the committing action resets it to shared. A native track is
// left to the delegate: it hears the SDK first and the store lags it by one confirmation, so
// following the store there too would send a stale mode over the one just applied. Changes are
// tracked on every notification, gated or not; only what changed since the delegate stopped
// hearing the SDK is sent.
export function followCommittedOutput(
	store: { getState(): any; subscribe(cb: () => void): () => void },
	delegateIsSilent: () => boolean = delegateSilent,
): () => void {
	let last = keyOf(committedOutput(store.getState()));
	return store.subscribe(() => {
		const out = committedOutput(store.getState());
		const key = keyOf(out);
		if (key === last) return;
		last = key;
		if (out && delegateIsSilent()) selectDevice(out.id, out.mode);
	});
}
