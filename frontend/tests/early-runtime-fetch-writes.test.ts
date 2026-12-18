// Tests the write slot of `early-runtime/fetch_proxy.js`: how the request cache learns of the writes
// TIDAL's page makes, since `window.fetch` is pinned and a wrapper assigned to it is never called.

import { expect, test } from "bun:test";

import { fragmentSource, runFragment } from "./helpers/early-runtime";

const source = await fragmentSource("fetch_proxy");

function pageWith(native: (input: any, init?: any) => Promise<Response>) {
	const window: any = { fetch: native };
	const slot: any = {};
	runFragment(source, { window, globalThis: slot });
	return { window, install: slot.__lunaFetchWriteTapInstall as (observer: unknown) => boolean };
}

test("a write is handed over with its url, whichever way the page names it, and a read is not", async () => {
	const { window, install } = pageWith(async () => new Response("{}"));
	const seen: string[] = [];
	install((url: string) => seen.push(url));

	await window.fetch("https://api.tidal.com/v1/playlists/a1b/items/2", { method: "delete" });
	await window.fetch(new Request("https://api.tidal.com/v1/playlists/a1b/items", { method: "POST" }));
	await window.fetch("https://api.tidal.com/v1/playlists/a1b/items");
	await window.fetch(new Request("https://api.tidal.com/v1/playlists/a1b"));

	expect(seen).toEqual(["https://api.tidal.com/v1/playlists/a1b/items/2", "https://api.tidal.com/v1/playlists/a1b/items"]);
});

test("the observer learns when the page has its answer, a failed one too, and never reads it", async () => {
	let fail = false;
	const { window, install } = pageWith(async () => (fail ? Promise.reject(new Error("offline")) : new Response("{}")));
	const settled: unknown[] = [];
	install((_url: string, done: Promise<unknown>) => done.then((value) => settled.push(value)));

	await window.fetch("https://api.tidal.com/v1/x/123", { method: "PUT" });
	fail = true;
	await expect(window.fetch("https://api.tidal.com/v1/x/123", { method: "PUT" })).rejects.toThrow("offline");
	await new Promise((resolve) => setTimeout(resolve, 0));

	expect(settled).toEqual([undefined, undefined]);
});

test("an observer that throws changes nothing for the page", async () => {
	const { window, install } = pageWith(async () => new Response("kept"));
	install(() => {
		throw new Error("observer bug");
	});
	const warn = console.warn;
	console.warn = () => {};
	try {
		expect(await (await window.fetch("https://api.tidal.com/v1/x/123", { method: "DELETE" })).text()).toBe("kept");
	} finally {
		console.warn = warn;
	}
});

test("the slot is one-shot: a second caller is refused, and so is anything that is not a function", () => {
	const { install } = pageWith(async () => new Response("{}"));

	expect(install("not a function")).toBe(false);
	expect(install(() => {})).toBe(true);
	expect(install(() => {})).toBe(false);
});
