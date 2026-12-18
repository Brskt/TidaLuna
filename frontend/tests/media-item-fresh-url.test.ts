// Tests `MediaItem.playbackInfo` and the questions answered from `MediaItem.formatInfo`
// (`plugins/lib/src/classes/MediaItem/MediaItem.ts`): a download started hours after the track's
// format was first asked for must hand Rust urls TIDAL signed for the download, while the format
// questions keep costing one request per quality.

import { beforeEach, expect, mock, setSystemTime, test } from "bun:test";

let requests: string[] = [];
let downloads: { urls: string[] }[] = [];
let heads: string[] = [];
let bts = false;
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

beforeEach(() => {
	requests = [];
	downloads = [];
	heads = [];
	bts = false;
	issuedAt.clear();
	setSystemTime();
	codecs = "mp4a.40.2";
});

test("a download after the format ask hands Rust freshly signed urls", async () => {
	const { item } = freshItem();
	expect(await item.fileExtension("HIGH")).toBe("m4a");

	await item.download("/music/a", "HIGH");

	expect(requests).toHaveLength(2);
	expect(downloads).toEqual([expect.objectContaining({ urls: ["https://cdn/init-2.mp4", "https://cdn/seg-2.mp4"] })]);
});

// The tracks endpoint answers a video's id with a 500: a video's format questions never reach it.
test("a video's format questions send no track playbackinfo", async () => {
	const id = String(++nextId);
	const item = new MediaItem(id, { type: "video", item: { id: Number(id), title: "v" } } as any, "video", {} as any);
	// Rust's last track format is on the page.
	(window as any).__LUNAR_MEDIA_FORMAT__ = { sampleRate: 44100 };
	expect(await item.updateFormat()).toBeUndefined();
	expect(await item.playbackInfo()).toBeUndefined();
	expect(requests).toEqual([]);
});

test("a download answers the path Rust wrote, not the one it was asked for", async () => {
	expect(await freshItem().item.download("/music/a?b.m4a", "HIGH")).toBe("/music/a_b.m4a");
});

// Rust writes the MP4 it remuxed: named `.flac`, players refuse the file.
test("a lossless DASH track is named for the MP4 it is written as", async () => {
	codecs = "flac";
	expect(await freshItem().item.fileExtension("HI_RES_LOSSLESS")).toBe("m4a");
});

// A signed url expires after an hour: the size read from it by a format question asked later must come from a fresh one.
test("a format question asked after an hour sizes the stream from a fresh url", async () => {
	bts = true;
	const start = Date.now();
	const id = String(++nextId);
	const item = new MediaItem(id, { item: { id: Number(id), title: "t", duration: 200 } } as any, "track", {} as any);
	expect(await item.fileExtension("LOSSLESS")).toBe("flac");
	setSystemTime(start + 2 * urlLifeMs);

	const format = await item.updateFormat("LOSSLESS");

	expect(format?.bytes).toBe(5_000_000);
	expect(heads).toEqual([expect.stringMatching(/^https:\/\/cdn\/audio-2\.flac$/)]);
});

// The format questions of one hour cost one request per quality.
test("format questions inside the hour cost one request per quality", async () => {
	bts = true;
	const id = String(++nextId);
	const item = new MediaItem(id, { item: { id: Number(id), title: "t", duration: 200 } } as any, "track", {} as any);
	await item.fileExtension("LOSSLESS");
	setSystemTime(Date.now() + 40 * 60_000);
	await item.updateFormat("LOSSLESS");
	await item.fileExtension("LOSSLESS");
	expect(requests).toHaveLength(1);
	expect(heads).toEqual(["https://cdn/audio-1.flac"]);
});
