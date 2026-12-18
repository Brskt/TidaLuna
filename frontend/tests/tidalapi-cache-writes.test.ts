// What `requestCache` keeps of `TidalApi.fetch` answers (`render/src/requestCache.ts`), and what a
// write makes it forget. A playlist read again after a change must be the changed one, whoever
// made the change: this library through Rust (the page's fetch never sees that) or TIDAL's own page
// through `fetch`.

import { beforeEach, expect, mock, test } from "bun:test";

import { fragmentSource, runFragment } from "./helpers/early-runtime";

type Reply = { status: number; statusText: string; json: () => Promise<unknown>; text: () => Promise<string>; headers: Headers };
const reply = (body: unknown): Reply => ({
	status: 200,
	statusText: "OK",
	json: async () => body,
	text: async () => JSON.stringify(body),
	headers: new Headers(),
});

const uuid = "7f3a9c21-1111-4222-8333-444455556666";
const other = "0b1d2e3f-aaaa-4bbb-8ccc-ddddeeeeffff";
// The server: what a playlist holds, and every request that reached it.
let playlists: Record<string, string[]> = {};
let requests: string[] = [];

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string, init?: { method?: string }) => {
		const method = init?.method ?? "GET";
		requests.push(`${method} ${url}`);
		const id = /playlists\/([\w-]+)/.exec(url)?.[1] ?? "";
		if (method === "DELETE") playlists[id] = playlists[id].slice(0, -1);
		if (url.includes("/items?")) {
			// Read as it arrives, answered a little later
			const body = { items: playlists[id].map((item) => ({ item })), totalNumberOfItems: playlists[id].length };
			await new Promise((resolve) => setTimeout(resolve, 20));
			return reply(body);
		}
		return reply({ data: [] });
	},
}));

// TIDAL's own page fetches through the pinned `window.fetch` of the early runtime, run for real: the
// cache learns of its writes from the tap that runtime keeps, which has to be there when the cache loads.
const page: any = {
	fetch: async (input: RequestInfo | URL, init?: RequestInit) => {
		const url = String(input);
		// TIDAL's page deletes a playlist by its `trn:playlist:<uuid>` name, in the query
		const deleted = /trn:playlist:([\w-]+)/.exec(url)?.[1];
		if (deleted !== undefined) playlists[deleted] = [];
		else if (init?.method !== undefined) playlists[/playlists\/([\w-]+)/.exec(url)![1]].pop();
		return new Response("{}");
	},
};
const slot: any = {};
runFragment(await fragmentSource("fetch_proxy"), { window: page, globalThis: slot });
(globalThis as any).__lunaFetchWriteTapInstall = slot.__lunaFetchWriteTapInstall;
(globalThis as any).location = { href: "https://desktop.tidal.com/" };

const { requestCache } = await import("../render/src/requestCache");
mock.module("@luna/core", () => ({ requestCache }));
mock.module("../plugins/lib/src/index.safe", () => ({
	unloads: new Set(),
	libTrace: { withSource: () => ({ trace: { err: { withContext: (c: string) => ({ throw: (m: string) => Promise.reject(new Error(`${c}: ${m}`)) }) } } }) },
}));
mock.module("../plugins/lib/src/redux", () => ({
	store: { getState: () => ({ session: { clientId: "cid", countryCode: "NZ" }, locale: { currentBundleName: "en-us" }, playbackControls: {} }) },
}));

const { TidalApi } = await import("../plugins/lib/src/classes/TidalApi");

const held = async (id: string) => (await TidalApi.playlistItems(id))?.items.map((row: any) => row.item) ?? [];
const ref = { id: "c", type: "tracks", meta: { itemId: "i3" } } as const;

beforeEach(() => {
	playlists = { [uuid]: ["a", "b", "c"], [other]: ["x", "y"] };
	requests = [];
	requestCache.clear();
});

test("a playlist read again after this library removed an item from it has lost the item", async () => {
	expect(await held(uuid)).toEqual(["a", "b", "c"]);

	await TidalApi.removePlaylistItems(uuid, [ref]);

	expect(await held(uuid)).toEqual(["a", "b"]);
});

test("a playlist read again after TIDAL's own page changed it has the change", async () => {
	expect(await held(uuid)).toEqual(["a", "b", "c"]);

	await page.fetch(`https://api.tidal.com/v1/playlists/${uuid}/items/2`, { method: "DELETE" });

	expect(await held(uuid)).toEqual(["a", "b"]);
});

test("a playlist TIDAL's own page deleted is not answered from what was kept of it", async () => {
	expect(await held(uuid)).toEqual(["a", "b", "c"]);

	await page.fetch(`https://desktop.tidal.com/v2/my-collection/playlists/folders/remove?trns=trn:playlist:${uuid}`, { method: "PUT" });

	expect(await held(uuid)).toEqual([]);
});

test("a write to one playlist leaves what is kept of another", async () => {
	await held(other);
	await held(uuid);
	requests = [];

	await TidalApi.removePlaylistItems(uuid, [ref]);
	await held(other);

	expect(requests.filter((r) => r.startsWith("GET"))).toEqual([]);
});

test("a read that started before a write is not kept as the answer after it", async () => {
	const slow = held(uuid);
	while (!requests.some((r) => r.startsWith("GET"))) await new Promise((resolve) => setTimeout(resolve, 1));
	await TidalApi.removePlaylistItems(uuid, [ref]);
	await slow;

	expect(await held(uuid)).toEqual(["a", "b"]);
});

test("the answers kept stop growing at a bound", async () => {
	for (let i = 0; i < 10_050; i++) await requestCache.get(`https://desktop.tidal.com/v1/tracks/${i + 100}?countryCode=NZ`, async () => ({ id: i }));

	expect(requestCache.stats().entries).toBeLessThanOrEqual(10_000);
});
