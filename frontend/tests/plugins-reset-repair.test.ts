// Tests the plugins.db part of `pendingRepairsMessage` and `deliverStoreRepair` in
// `src/store-repair.ts`: one pull, one banner, one acknowledgement for every repair owed.

import { expect, test } from "bun:test";

import { deliverStoreRepair, pendingRepairsMessage, pluginsResetMessage, type BannerScreen, type PendingRepairs, type StoreRepair } from "../src/store-repair";

const settings: StoreRepair = { turnedOff: ["video.codec_enabled"], trust: "dropped", saved: true };

test("one banner and one acknowledgement are made for both repairs", async () => {
	const events: string[] = [];
	const shown = new Set<string>();
	const screen: BannerScreen = { shown: (message) => shown.has(message), watch: () => () => {} };
	const store = {
		dispatch: (action: any) => {
			events.push(`banner:${action.payload.message}`);
			shown.add(action.payload.message);
		},
	};
	const pending: PendingRepairs = { ...settings, plugins: { asides: ["/d/a"] } };

	await deliverStoreRepair(store, async () => pending, screen, () => events.push("ack"));

	expect(events).toEqual([`banner:${pendingRepairsMessage(pending)}`, "ack"]);
});

test("a salvage names what it removed and never says everything is gone", () => {
	const discarded = ["a", "b", "c", "d", "e", "f"].map((name) => ({ url: `https://x/${name}`, name, why: "its stored code could not be read" }));
	discarded[0] = { url: "https://x/a", why: "its stored entry could not be read" };

	const message = pluginsResetMessage({ asides: [], salvaged: true, incomplete: true, discarded });

	expect(message).not.toContain("are gone");
	expect(message).toContain("Some plugins or stored data could not be recovered and may be missing.");
	expect(message).toContain("https://x/a (its stored entry could not be read), b (its stored code could not be read)");
	expect(message).toContain("e (its stored code could not be read) and 1 more.");
	expect(message).not.toContain("f (");
});
