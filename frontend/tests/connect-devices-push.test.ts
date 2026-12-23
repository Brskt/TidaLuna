// The device list `setupConnectEventListeners` (`src/connect/index.ts`) dispatches to TIDAL's store.

import { expect, mock, test } from "bun:test";

const { setupConnectEventListeners } = await import("../src/connect");

test("a pushed device list reaches TIDAL's store", () => {
	const dispatch = mock();
	void setupConnectEventListeners({ dispatch, getState: () => ({}) } as never, async () => {});
	// Rust posts a bare array.
	(window as any).__LUNAR_IPC_EMIT__("connect.devices_received", [{ id: "d1" }]);

	const payload = { deviceType: "tidalConnect", devices: [{ id: "d1" }] };
	expect(dispatch).toHaveBeenCalledWith({ type: "remotePlayback/DEVICES_RECEIVED", payload });
});
