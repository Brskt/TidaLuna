// TIDAL reconnects its persisted device by itself (boot, every login) through the same call as a
// click in its list. Only a click may take a lost device back: no other connect is marked as one.

import { expect, mock, test } from "bun:test";
import { bootStubs, initSettled } from "./helpers/boot-stubs";
import type { SentIpc } from "./setup";

let picked: { fullname: string } | null = null;
let published = true;
mock.module("../plugins/lib/src/redux/store", () => ({
	store: {
		getState: () => {
			if (!published) throw Object.assign(new Error("not yet"), { name: "StoreNotPublishedError" });
			return { remotePlayback: { deviceToConnectTo: picked }, playQueue: { currentIndex: 0, elements: [] }, playbackControls: {} };
		},
		dispatch: () => {},
		subscribe: () => () => {},
	},
}));
bootStubs();
await import("../src/index");
await initSettled();

test("only the connect TIDAL's pick waits on is marked as picked", () => {
	const marked = (fullname: string) => {
		void (window as any).nativeInterface.tidalConnect.connectToDevice({ fullname });
		return ((globalThis as any).__LUNAR_TEST_IPC__ as SentIpc[]).at(-1)!.args[1];
	};

	expect(marked("a")).toBe(false);
	picked = { fullname: "a" };
	expect(marked("b")).toBe(false);
	expect(marked("a")).toBe(true);
	// TIDAL's boot reconnect can run before the store is published: it must still be asked.
	published = false;
	expect(marked("a")).toBe(false);
});
