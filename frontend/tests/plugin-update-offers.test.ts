// The Update button stores the version its dialog showed and no other, never turns on a plugin that
// is off, and the offers read from Rust keep the newest answer when two reads cross.

import { beforeEach, expect, mock, test } from "bun:test";

const BASE = "https://x/update-offers/";
const calls: { channel: string; args: any[] }[] = [];
const answers = new Map<string, (...args: any[]) => any>();

// Only this file's urls and channels are answered here; every other call goes to the real `invokeIpc`.
const ipc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...ipc,
	invokeIpc: (channel: string, ...args: any[]) => {
		const mine = channel === "plugin.pending_updates" || String(args[0] ?? "").startsWith(BASE);
		if (!mine) return ipc.invokeIpc(channel, ...args);
		calls.push({ channel, args });
		const answer = answers.get(channel);
		return Promise.resolve(answer ? answer(...args) : true);
	},
}));

const { LunaPlugin } = await import("../src/plugins/luna-plugin");

const offer = (url: string, token: string) => ({ url, hash: `h-${token}`, manifest: `{"name":"P","version":"${token}"}`, token });
const channels = () => calls.map((call) => call.channel);

beforeEach(() => {
	calls.length = 0;
	answers.clear();
	console.error = () => {};
});

test("an update of a plugin that is off stores the shown version and does not start it", async () => {
	const url = `${BASE}off`;
	const plugin = LunaPlugin.fromPluginInfo({ url, name: "Off", manifest: "{}", enabled: false, installed: true });
	plugin.takeOffer(offer(url, "2"));
	answers.set("plugin.update", () => ({ outcome: "updated", hash: "h-2", manifest: '{"name":"Off","version":"2"}' }));

	await plugin.acceptUpdate();

	expect(calls.find((call) => call.channel === "plugin.update")?.args).toStrictEqual([url, "2"]);
	expect(channels()).not.toContain("plugin.unload");
	expect(channels()).not.toContain("plugin.enable");
	expect(plugin.pendingUpdate._).toBeUndefined();
});

test("an update whose permission step throws applies nothing", async () => {
	const url = `${BASE}refused`;
	const plugin = LunaPlugin.fromPluginInfo({ url, name: "Refused", manifest: "{}", enabled: false, installed: true });
	plugin.takeOffer(offer(url, "2"));

	await expect(plugin.acceptUpdate(undefined, () => { throw new Error("revoke failed"); })).rejects.toThrow("revoke failed");
	expect(channels()).not.toContain("plugin.update");
	expect(plugin.pendingUpdate._?.version).toBe("2");
});

test("a source that moved since the dialog stores nothing and offers what it serves now", async () => {
	const url = `${BASE}moved`;
	const plugin = LunaPlugin.fromPluginInfo({ url, name: "Moved", manifest: "{}", enabled: false, installed: true });
	plugin.takeOffer(offer(url, "2"));
	answers.set("plugin.update", () => ({ outcome: "superseded", ...offer(url, "3") }));

	await plugin.acceptUpdate();

	expect(plugin.pendingUpdate._?.version).toBe("3");
	expect(plugin.store.package.version).toBeUndefined();
});

test("an older read of the offers arriving last does not undo a newer one", async () => {
	const url = `${BASE}crossed`;
	const plugin = LunaPlugin.fromPluginInfo({ url, name: "Crossed", manifest: "{}", enabled: true, installed: true });
	const replies: ((rows: unknown) => void)[] = [];
	answers.set("plugin.pending_updates", () => new Promise((resolve) => replies.push(resolve)));

	const older = LunaPlugin.syncOffers();
	const newer = LunaPlugin.syncOffers();
	replies[1]([offer(url, "3")]);
	await newer;
	replies[0]([]);
	await older;

	expect(plugin.pendingUpdate._?.version).toBe("3");
	const shown = plugin.pendingUpdate._;
	answers.set("plugin.pending_updates", () => [offer(url, "3")]);
	await LunaPlugin.syncOffers();
	// The same version keeps its object: the button reads it as an external store.
	expect(plugin.pendingUpdate._).toBe(shown);
});
