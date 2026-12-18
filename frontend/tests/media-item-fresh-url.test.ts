// Tests `MediaItem.playbackInfo` and the questions answered from `MediaItem.formatInfo`
// (`plugins/lib/src/classes/MediaItem/MediaItem.ts`): a download started hours after the track's
// format was first asked for must hand Rust urls TIDAL signed for the download, while the format
// questions keep costing one request per quality.

import { beforeEach, expect, mock, test } from "bun:test";

let requests: string[] = [];
let downloads: { urls: string[] }[] = [];

// A DASH playbackinfo answer; its manifest text names the request that produced it.
const dashAnswer = (nth: number) => ({
	status: 200,
	statusText: "OK",
	json: async () => ({
		manifestMimeType: "application/dash+xml",
		manifest: btoa(`dash-${nth}`),
		audioQuality: "HIGH",
		bitDepth: 16,
		sampleRate: 44100,
	}),
});

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string) => {
		requests.push(url);
		return dashAnswer(requests.length);
	},
	// Rust reads the manifest and answers its urls; here the text it was given names them.
	invokeIpc: async (channel: string, ...args: any[]) => {
		if (channel === "player.parse_dash") {
			const nth = String(args[0]).replace("dash-", "");
			return { initUrl: `https://cdn/init-${nth}.mp4`, segmentUrls: [`https://cdn/seg-${nth}.mp4`], codec: "mp4a.40.2" };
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
mock.module("@luna/core", () => ({
	ftch: {},
	ReactiveStore: { getStore: () => ({}) },
	BoundedCache: class {},
}));
mock.module("../plugins/lib/src/index.safe", () => ({ libTrace: { withSource: () => ({ trace: tracer }) }, unloads: new Set() }));
const store = { getState: () => ({ session: { clientId: "cid", countryCode: "NZ" }, settings: { language: "en_US" } }) };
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
