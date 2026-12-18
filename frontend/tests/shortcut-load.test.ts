// Shortcut keeps the keys a user rebound and the switches they turned off in a store that loads
// without a top level await. A key pressed or a shortcut changed before that load ends must not run
// the default keys of a shortcut the user rebound, run one they turned off, lose a change, or leave
// every shortcut dead when the store cannot be read.
import { afterEach, beforeEach, expect, mock, test } from "bun:test";

// bun has no IndexedDB: a Map stands in for it, behind a gate that holds every read until `release`
const disk = new Map<string, unknown>();
let release!: () => void;
let gate!: Promise<void>;
let reads: "work" | "fail" = "work";
mock.module("idb-keyval", () => ({
	createStore: () => ({}),
	get: async (key: string) => {
		await gate;
		if (reads === "fail") throw new Error("idb is down");
		return structuredClone(disk.get(key));
	},
	set: async (key: string, value: unknown) => void disk.set(key, structuredClone(value)),
	del: async (key: string) => void disk.delete(key),
	keys: async () => [...disk.keys()],
}));

const reported: unknown[][] = [];
const libUnloads = new Set<() => void>();
mock.module("../plugins/lib/src/index.safe", () => ({
	libTrace: {
		withSource: () => ({
			trace: { msg: { warn: () => {}, err: { withContext: (...context: unknown[]) => (err: unknown) => reported.push([...context, err]) } } },
		}),
	},
	unloads: libUnloads,
}));
const { ReactiveStore } = await import("../render/src/ReactiveStore");
const { unloadSet } = await import("../render/src/helpers/unloadSet");
mock.module("@luna/core", () => ({ ReactiveStore, unloadSet }));

type ShortcutClass = typeof import("../plugins/lib/src/classes/Shortcut").Shortcut;
let boots = 0;
/** A fresh evaluation of the module on the disk as it is: what a reload of the page does */
const boot = async (): Promise<ShortcutClass> => {
	await unloadSet(libUnloads);
	ReactiveStore.Storages = {};
	gate = new Promise<void>((resolve) => (release = resolve));
	return (await import(`../plugins/lib/src/classes/Shortcut?boot${++boots}`)).Shortcut;
};
const settle = async () => {
	for (let i = 0; i < 5; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};
const loaded = async () => {
	release();
	await settle();
};

const press = (key: string, init: KeyboardEventInit = {}) => {
	const event = new KeyboardEvent("keydown", { key, code: key.length === 1 ? `Key${key.toUpperCase()}` : key, bubbles: true, cancelable: true, ...init });
	document.body.dispatchEvent(event);
	return event;
};

const plugin = new Set<() => void>();
beforeEach(() => {
	disk.clear();
	reads = "work";
	reported.length = 0;
});
afterEach(async () => {
	await unloadSet(plugin);
	await unloadSet(libUnloads);
});

test("a key pressed before the stored keys load runs nothing, then only the user's keys run", async () => {
	disk.set("keys", { a: ["Ctrl+Alt+F8"] });
	const Shortcut = await boot();
	const action = mock(() => {});
	Shortcut.register(plugin, { id: "a", keys: "Delete", action });

	const early = press("Delete");
	expect(action).not.toHaveBeenCalled();
	expect(early.defaultPrevented).toBe(false);

	await loaded();
	expect(press("Delete").defaultPrevented).toBe(false);
	expect(action).not.toHaveBeenCalled();
	expect(press("F8", { ctrlKey: true, altKey: true }).defaultPrevented).toBe(true);
	expect(action).toHaveBeenCalledTimes(1);
});

test("a shortcut the user turned off stays off before and after the load", async () => {
	disk.set("enabled", { a: false });
	const Shortcut = await boot();
	const action = mock(() => {});
	const shortcut = Shortcut.register(plugin, { id: "a", keys: "Ctrl+Alt+F7", action });

	press("F7", { ctrlKey: true, altKey: true });
	await loaded();
	press("F7", { ctrlKey: true, altKey: true });

	expect(action).not.toHaveBeenCalled();
	expect(shortcut.enabled).toBe(false);
});

test("the settings list is told when the stored keys are in", async () => {
	disk.set("keys", { a: ["Ctrl+Alt+F6"] });
	const Shortcut = await boot();
	const shortcut = Shortcut.register(plugin, { id: "a", keys: "Delete", action: () => {} });
	const seen: string[][] = [];
	Shortcut.version.onValue(() => seen.push(shortcut.keys));

	await loaded();

	expect(seen.at(-1)).toEqual(["Ctrl+Alt+F6"]);
});

test("a rebind made before the load is kept, saved next to the stored ones, and honoured after a reload", async () => {
	disk.set("keys", { b: ["Ctrl+Alt+F5"] });
	const Shortcut = await boot();
	const action = mock(() => {});
	const shortcut = Shortcut.register(plugin, { id: "a", keys: "Delete", action });
	shortcut.setKeys(["ctrl+k"]);

	await loaded();
	expect(shortcut.keys).toEqual(["Ctrl+K"]);
	expect(press("k", { ctrlKey: true }).defaultPrevented).toBe(true);
	expect(disk.get("keys")).toEqual({ a: ["Ctrl+K"], b: ["Ctrl+Alt+F5"] });

	await unloadSet(plugin);
	const Reloaded = await boot();
	const again = mock(() => {});
	Reloaded.register(plugin, { id: "a", keys: "Delete", action: again });
	await loaded();
	expect(press("Delete").defaultPrevented).toBe(false);
	expect(press("k", { ctrlKey: true }).defaultPrevented).toBe(true);
	expect(again).toHaveBeenCalledTimes(1);
});

test("a switch turned off and a rebind undone before the load are saved", async () => {
	disk.set("keys", { a: ["Ctrl+Alt+F4"], b: ["Ctrl+Alt+F3"] });
	const Shortcut = await boot();
	const a = Shortcut.register(plugin, { id: "a", keys: "Delete", action: () => {} });
	const b = Shortcut.register(plugin, { id: "b", keys: "Insert", action: () => {} });
	a.setKeys();
	b.setEnabled(false);

	await loaded();

	expect(a.keys).toEqual(["Delete"]);
	expect(a.isRebound).toBe(false);
	expect(b.enabled).toBe(false);
	expect(disk.get("keys")).toEqual({ b: ["Ctrl+Alt+F3"] });
	expect(disk.get("enabled")).toEqual({ b: false });
});

test("a change after the load is saved", async () => {
	const Shortcut = await boot();
	const shortcut = Shortcut.register(plugin, { id: "a", keys: "Delete", action: () => {} });
	await loaded();

	shortcut.setKeys(["alt+j"]);
	shortcut.setEnabled(false);
	await settle();

	expect(disk.get("keys")).toEqual({ a: ["Alt+J"] });
	expect(disk.get("enabled")).toEqual({ a: false });
});

test("two shortcuts on one key keep their order across the load", async () => {
	disk.set("keys", { second: ["Ctrl+Alt+F2"] });
	const Shortcut = await boot();
	const first = mock(() => false);
	const second = mock(() => {});
	Shortcut.register(plugin, { id: "first", keys: "Ctrl+Alt+F2", action: first });
	Shortcut.register(plugin, { id: "second", keys: "Ctrl+Alt+F1", action: second });

	await loaded();
	press("F2", { ctrlKey: true, altKey: true });

	expect(first).toHaveBeenCalledTimes(1);
	expect(second).toHaveBeenCalledTimes(1);
});

test("when the store cannot be read, shortcuts still work with their defaults and the error is reported", async () => {
	reads = "fail";
	const Shortcut = await boot();
	const action = mock(() => {});
	const shortcut = Shortcut.register(plugin, { id: "a", keys: "Ctrl+Alt+F10", action });

	await loaded();

	expect(press("F10", { ctrlKey: true, altKey: true }).defaultPrevented).toBe(true);
	expect(action).toHaveBeenCalledTimes(1);
	expect(reported).toHaveLength(1);
	shortcut.setEnabled(false);
	expect(shortcut.enabled).toBe(false);
});
