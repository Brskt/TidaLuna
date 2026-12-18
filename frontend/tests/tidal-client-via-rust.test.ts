// `viaRust` (`plugins/lib/src/classes/TidalApi/viaRust.ts`) around TIDAL's real API client: what
// reaches Rust, and what the caller gets back. Rust leaves an authorization it is given as it is.
import { beforeEach, expect, mock, test } from "bun:test";
import { createAPIClient } from "@tidal-music/api";

type Sent = { url: string; method?: string; headers?: Record<string, string>; body?: string };
let sent: Sent[] = [];
let answers: { status: number; body?: string }[] = [];

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string, init: Omit<Sent, "url">) => {
		sent.push({ url, ...init });
		const { status, body = "" } = answers.shift()!;
		return { ok: status < 300, status, statusText: "", url, headers: new Headers(), text: async () => body, json: async () => JSON.parse(body) };
	},
}));
const { noCredentials, viaRust } = await import("../plugins/lib/src/classes/TidalApi/viaRust");
const client = viaRust(createAPIClient(noCredentials as any));

beforeEach(() => {
	sent = [];
});

test("no request carries an authorization, and an edit keeps its body", async () => {
	answers = [{ status: 201, body: '{"data":{"id":"new"}}' }, { status: 204 }];

	const created = await client.POST("/playlists", { body: { data: { type: "playlists", attributes: { name: "é" } } } } as any);
	const removed = await client.DELETE("/playlists/{id}/relationships/items", { params: { path: { id: "p" } }, body: { data: [] } } as any);

	expect((created.data as any).data.id).toBe("new");
	expect(removed.response.ok).toBe(true);
	expect(sent.map(({ method, url, body }) => [method, url, body])).toEqual([
		["POST", "https://openapi.tidal.com/v2/playlists", '{"data":{"type":"playlists","attributes":{"name":"é"}}}'],
		["DELETE", "https://openapi.tidal.com/v2/playlists/p/relationships/items", '{"data":[]}'],
	]);
	for (const { headers } of sent) expect(Object.keys(headers ?? {}).map((name) => name.toLowerCase())).not.toContain("authorization");
});

test("a read is asked once more when TIDAL is busy, an edit never is", async () => {
	answers = [{ status: 503 }, { status: 200, body: "{}" }, { status: 503 }];

	expect((await client.GET("/tracks/{id}", { params: { path: { id: "1" } } } as any)).response.status).toBe(200);
	expect((await client.POST("/playlists", { body: {} } as any)).response.status).toBe(503);

	expect(sent).toHaveLength(3);
});
