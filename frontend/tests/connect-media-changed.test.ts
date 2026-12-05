// What `setupConnectEventListeners` (`src/connect/index.ts`) dispatches to TIDAL's store on a media change.

import { beforeEach, expect, mock, test } from "bun:test";

type Action = { type: string; payload?: any };

let snapshotMedia: unknown;
const ipc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...ipc,
	invokeIpc: (channel: string, ...args: unknown[]) =>
		channel === "connect.get_state" ? Promise.resolve({ media: snapshotMedia }) : ipc.invokeIpc(channel, ...args),
}));

const { setupConnectEventListeners } = await import("../src/connect");

let log: Action[] = [];
const store = { dispatch: (action: Action) => log.push(action), getState: () => ({}) } as never;
const emit = (channel: string, payload?: unknown) => (window as any).__LUNAR_IPC_EMIT__(channel, payload);
const mediaChanges = () => log.filter((a) => a.type === "remotePlayback/tidalConnect/MEDIA_CHANGED").map((a) => a.payload);

beforeEach(() => {
	log = [];
	const listeners = (window as any).__LUNAR_IPC_LISTENERS__;
	for (const channel of Object.keys(listeners)) delete listeners[channel];
});

test("a media change reaches TIDAL with an own customData key, from the snapshot as from a push", async () => {
	snapshotMedia = { itemId: "i", mediaId: "1", metadata: { duration: 1000 } };
	await setupConnectEventListeners(store, async () => {});
	emit("connect.media_changed", { itemId: "j", mediaId: "2", metadata: { duration: 2000 } });

	const heard = mediaChanges();
	expect(heard.map((p) => p.mediaId)).toEqual(["1", "2"]);
	for (const payload of heard) expect(Object.hasOwn(payload, "customData")).toBe(true);
});

test("a media change that is not an object is not dispatched, nor a snapshot that heard none", async () => {
	snapshotMedia = undefined;
	await setupConnectEventListeners(store, async () => {});
	for (const payload of [undefined, null]) {
		emit("connect.media_changed", payload);
	}

	expect(mediaChanges()).toEqual([]);
});
