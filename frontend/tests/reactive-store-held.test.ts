// A bounded store releases only what nobody holds: a MediaItem kept by ContentBase or a plugin past the
// bound would otherwise stop saving its format without a sign.
import { expect, mock, test } from "bun:test";

// bun has no IndexedDB: a Map stands in for it, the store, BoundedCache and oby are the real ones
const disk = new Map<string, unknown>();
mock.module("idb-keyval", () => ({
	createStore: () => ({}),
	get: async (key: string) => structuredClone(disk.get(key)),
	set: async (key: string, value: unknown) => void disk.set(key, structuredClone(value)),
	del: async (key: string) => void disk.delete(key),
	keys: async () => [...disk.keys()],
}));
const { ReactiveStore } = await import("../render/src/ReactiveStore");

const settle = async () => {
	for (let i = 0; i < 3; i++) await new Promise<void>((resolve) => setImmediate(resolve));
};
let storeId = 0;
const newStore = (maxSize: number) => ReactiveStore.getStore(`held-store-${++storeId}`, maxSize);
const diskOf = (store: ReactiveStore, key: string) => disk.get(key) as any;

test("an object the cache dropped but a caller holds is still persisted and still the object for its key", async () => {
	const store = newStore(8);
	const held: any = await store.getReactive("held", { format: {} });
	for (let i = 0; i < 20; i++) await store.getReactive(`other${i}`, { format: {} });

	held.format.LOSSLESS = { bytes: 123 };
	await settle();

	expect(diskOf(store, "held")).toEqual({ format: { LOSSLESS: { bytes: 123 } } });
	expect(await store.getReactive("held", { format: {} })).toBe(held);
});

test("an object nobody holds any more is released past the bound", async () => {
	const store = newStore(8);
	for (let i = 0; i < 300; i++) {
		const reactive: any = await store.getReactive(`k${i}`, { format: {} });
		reactive.format.A = { bytes: i };
	}
	await settle();
	for (let i = 0; i < 5; i++) {
		Bun.gc(true);
		await settle();
	}
	const internals = store as any;
	expect(internals.reactiveCache.size).toBe(8);
	expect(internals.reactiveHeld.size).toBeLessThanOrEqual(8 + 1);
	expect(Object.keys(internals.pendingWrites).length).toBe(0);
});

test("deleting a key stops a held object that the cache dropped from writing it back", async () => {
	const store = newStore(2);
	const held: any = await store.getReactive("gone", { n: 0 });
	for (let i = 0; i < 5; i++) await store.getReactive(`other${i}`, { n: 0 });

	await store.del("gone");
	held.n = 1;
	await settle();

	expect(disk.has("gone")).toBe(false);
});
