// Tests what a refused (403/404) playbackinfo ask leaves behind: `TidalApi.playbackInfo`'s mark of an
// unavailable track and `MediaItem.formatInfo`'s memo. A track TIDAL answered for before is served again,
// one it never answered for is asked once.

import { beforeEach, expect, mock, setSystemTime, test } from "bun:test";

let requests: string[] = [];
let downloads: { urls: string[] }[] = [];
let heads: string[] = [];
let bts = false;
let deny = 0;
// Overrides the answer per request (url, nth) when set
let script: ((url: string, nth: number) => Promise<any> | any) | undefined;
const refused = (status = 403) => ({ status, statusText: "Denied", headers: new Headers(), json: async () => undefined });
const urlLifeMs = 3_600_000;
const issuedAt = new Map<string, number>();

// A DASH playbackinfo answer; its manifest's urls name the request that produced it.
let codecs = "mp4a.40.2";
const mpd = (nth: number) =>
	`<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT4S"><Period><AdaptationSet contentType="audio"><Representation id="0" codecs="${codecs}" bandwidth="96000" audioSamplingRate="44100"><SegmentTemplate timescale="1" duration="4" initialization="https://cdn/init-${nth}.mp4" media="https://cdn/seg-${nth}.mp4"/></Representation></AdaptationSet></Period></MPD>`;
const dashAnswer = (nth: number) => ({
	status: 200,
	statusText: "OK",
	json: async () => ({
		manifestMimeType: "application/dash+xml",
		manifest: btoa(mpd(nth)),
		audioQuality: "HIGH",
		bitDepth: 16,
		sampleRate: 44100,
	}),
});

// A BTS playbackinfo answer: its url is signed for an hour from the request that produced it.
const btsAnswer = (nth: number) => {
	const url = `https://cdn/audio-${nth}.flac`;
	issuedAt.set(url, Date.now());
	return {
		status: 200,
		statusText: "OK",
		json: async () => ({
			manifestMimeType: "application/vnd.tidal.bts",
			manifest: btoa(JSON.stringify({ mimeType: "audio/flac", codecs: "flac", encryptionType: "NONE", keyId: "", urls: [url] })),
			audioQuality: "LOSSLESS",
			bitDepth: 16,
			sampleRate: 44100,
		}),
	};
};

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string) => {
		requests.push(url);
		if (script) return script(url, requests.length);
		if (deny) return { status: deny, statusText: "Denied", headers: new Headers(), json: async () => undefined };
		return bts ? btsAnswer(requests.length) : dashAnswer(requests.length);
	},
	invokeIpc: async (channel: string, ...args: any[]) => {
		if (channel === "proxy.head") {
			heads.push(args[0]);
			const expired = Date.now() - (issuedAt.get(args[0]) ?? 0) > urlLifeMs;
			return expired ? { status: 403, contentLength: 0 } : { status: 200, contentLength: 5_000_000 };
		}
		if (channel !== "plugin.download") return;
		downloads.push(JSON.parse(args[0]));
		return "/music/a_b.m4a";
	},
}));

const tracer: any = {
	withSource: () => ({ trace: tracer }),
	err: { withContext: () => ({ throw: (m: string) => Promise.reject(new Error(m)) }) },
};
const { requestCache } = await import("../render/src/requestCache");
mock.module("@luna/core", () => ({
	requestCache,
	LunaPlugin: {},
	findModuleProperty: () => undefined,
	ftch: {},
	ReactiveStore: { getStore: () => ({}) },
	BoundedCache: class {},
}));
mock.module("../plugins/lib/src/index.safe", () => ({ libTrace: { withSource: () => ({ trace: tracer }) }, unloads: new Set() }));
const store = { getState: () => ({ session: { clientId: "cid", countryCode: "NZ" }, locale: { currentBundleName: "en-us" }, playbackControls: {} }) };
mock.module("../plugins/lib/src/redux", () => ({ store, intercept: () => () => {}, replacementTrackId: () => undefined }));
mock.module("../plugins/lib/src/classes/Album", () => ({ Album: class {} }));
mock.module("../plugins/lib/src/classes/Artist", () => ({ Artist: class {} }));
mock.module("../plugins/lib/src/classes/PlayState", () => ({ PlayState: {} }));
mock.module("../plugins/lib/src/classes/ContentBase", () => ({
	ContentBase: class {
		static pinInstance() {}
		static unpinInstance() {}
	},
}));
mock.module("../plugins/lib/src/classes/MediaItem/MediaItem.tags", () => ({ availableTags: {}, makeTags: () => ({}), MetaTags: class {} }));

const { MediaItem } = await import("../plugins/lib/src/classes/MediaItem/MediaItem");
let nextId = 5000;
const freshItem = () => {
	const id = String(++nextId);
	const cache: any = {};
	const item = new MediaItem(id, { item: { id: Number(id), title: "t" } } as any, "track", cache);
	return { item, cache };
};


const { TidalApi } = await import("../plugins/lib/src/classes/TidalApi");
beforeEach(() => {
	requests = [];
	downloads = [];
	heads = [];
	bts = true;
	deny = 0;
	script = undefined;
	issuedAt.clear();
	setSystemTime();
	requestCache.clear();
});
const track = () => {
	const id = String(++nextId);
	return new MediaItem(id, { item: { id: Number(id), title: "t", duration: 200 } } as any, "track", {} as any);
};

// An answer older than the urls' life is asked again by updateFormat; TIDAL refuses that ask once.
test("a refused refresh does not make a track that answered unavailable", async () => {
	const item = track();
	expect(await item.fileExtension("LOSSLESS")).toBe("flac");
	setSystemTime(Date.now() + 50 * 60_000);
	deny = 403;
	await item.updateFormat("LOSSLESS");
	deny = 0;
	expect(await item.fileExtension("LOSSLESS")).toBe("flac");
});

test("a refused playbackInfo of a track that answered is asked again on the next question", async () => {
	const id = ++nextId;
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeDefined();
	deny = 403;
	expect(await TidalApi.playbackInfo(id, "LOSSLESS")).toBeUndefined();
	deny = 0;
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeDefined();
	expect(await TidalApi.playbackInfo(id, "LOSSLESS")).toBeDefined();
});

// The same track reaches playbackInfo as a number (MediaItem.servedId) and as a string (stream-info, AudioCache)
test("a refusal of a track that answered under the other id type is asked again", async () => {
	const num = ++nextId;
	expect(await TidalApi.playbackInfo(num, "HIGH")).toBeDefined();
	deny = 403;
	expect(await TidalApi.playbackInfo(String(num), "LOSSLESS")).toBeUndefined();
	deny = 0;
	expect(await TidalApi.playbackInfo(String(num), "HIGH")).toBeDefined();

	const str = String(++nextId);
	expect(await TidalApi.playbackInfo(str, "HIGH")).toBeDefined();
	deny = 403;
	expect(await TidalApi.playbackInfo(Number(str), "LOSSLESS")).toBeUndefined();
	deny = 0;
	expect(await TidalApi.playbackInfo(Number(str), "HIGH")).toBeDefined();
});

test("a MediaItem answer (number id) protects the track from a refusal on the string id of the Rust load path", async () => {
	const item = track();
	expect(await item.fileExtension("LOSSLESS")).toBe("flac");
	deny = 403;
	expect(await TidalApi.playbackInfo(String(item.servedId), "HIGH")).toBeUndefined();
	deny = 0;
	expect(await TidalApi.playbackInfo(String(item.servedId), "HIGH")).toBeDefined();
});

// A refusal that resolves before an overlapping served ask does not outlive it
test("a served answer lifts the mark of an overlapping refusal", async () => {
	const id = ++nextId;
	let release!: () => void;
	const gate = new Promise<void>((r) => (release = r));
	script = async (url) => {
		if (url.includes("audioquality=LOSSLESS")) {
			await gate;
			return btsAnswer(1);
		}
		return refused();
	};
	const refusedAsk = TidalApi.playbackInfo(id, "HIGH");
	const servedAsk = TidalApi.playbackInfo(id, "LOSSLESS");
	expect(await refusedAsk).toBeUndefined();
	release();
	expect(await servedAsk).toBeDefined();
	script = undefined;
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeDefined();
});

test("an older refusal resolving after a served answer does not mark the track", async () => {
	const id = ++nextId;
	let release!: () => void;
	const gate = new Promise<void>((r) => (release = r));
	script = async (url) => {
		if (url.includes("audioquality=HIGH")) {
			await gate;
			return refused();
		}
		return btsAnswer(1);
	};
	const refusedAsk = TidalApi.playbackInfo(id, "HIGH");
	expect(await TidalApi.playbackInfo(id, "LOSSLESS")).toBeDefined();
	release();
	expect(await refusedAsk).toBeUndefined();
	script = undefined;
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeDefined();
});

// A track really removed after it answered is asked once per ask, never marked
test("refusal, served, refusal: one request per ask", async () => {
	const id = ++nextId;
	deny = 403;
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeUndefined();
	deny = 0;
	script = undefined;
	// marked: never answered, so asked once only
	expect(await TidalApi.playbackInfo(id, "HIGH")).toBeUndefined();
	expect(requests).toHaveLength(1);
	const other = ++nextId;
	expect(await TidalApi.playbackInfo(other, "HIGH")).toBeDefined();
	deny = 403;
	for (let i = 0; i < 3; i++) expect(await TidalApi.playbackInfo(other, i % 2 ? "HIGH" : "LOSSLESS")).toBeUndefined();
	expect(requests).toHaveLength(1 + 1 + 3);
});

// The mark stays what stops a track that is gone from being asked at every hover
test("a track that never answered is asked once, whatever the quality", async () => {
	deny = 404;
	const id = ++nextId;
	for (const quality of <const>["LOSSLESS", "HIGH", "LOSSLESS"]) expect(await TidalApi.playbackInfo(id, quality)).toBeUndefined();
	expect(requests).toHaveLength(1);
});

test("a track that never answered stays unavailable to the format questions without asking again", async () => {
	deny = 403;
	const item = track();
	await expect(item.fileExtension("LOSSLESS")).rejects.toThrow("is not available");
	await expect(item.fileExtension("LOSSLESS")).rejects.toThrow("is not available");
	expect(requests).toHaveLength(1);
});
