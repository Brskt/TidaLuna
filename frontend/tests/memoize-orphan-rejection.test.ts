// A failing ask through a memoized `MediaItem` question (`formatInfo`) reaches its caller as one
// rejection and leaves nothing else behind: `@inrixia/helpers` memoize once re-threw from the
// `.catch` that drops a failed entry, an orphan "Uncaught (in promise)" per failing call.

import { expect, mock, test } from "bun:test";

let requests: string[] = [];
let failing = false;

const mpd = `<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" mediaPresentationDuration="PT4S"><Period><AdaptationSet contentType="audio"><Representation id="0" codecs="mp4a.40.2" bandwidth="96000" audioSamplingRate="44100"><SegmentTemplate timescale="1" duration="4" initialization="https://cdn/init.mp4" media="https://cdn/seg.mp4"/></Representation></AdaptationSet></Period></MPD>`;

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string) => {
		requests.push(url);
		if (failing) throw new Error("playbackinfo unreachable");
		return {
			status: 200,
			statusText: "OK",
			json: async () => ({ manifestMimeType: "application/dash+xml", manifest: btoa(mpd), audioQuality: "HIGH", bitDepth: 16, sampleRate: 44100 }),
		};
	},
	invokeIpc: async () => undefined,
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
let nextId = 7000;
const freshItem = () => {
	const id = String(++nextId);
	return new MediaItem(id, { item: { id: Number(id), title: "t" } } as any, "track", {} as any);
};

// An orphan is reported on a task after the rejection it derives from: a macrotask turn lets it surface.
const orphansOf = async (run: () => Promise<unknown>) => {
	const seen: unknown[] = [];
	const onOrphan = (reason: unknown) => seen.push(reason);
	process.on("unhandledRejection", onOrphan);
	try {
		await run();
		await new Promise((resolve) => setImmediate(resolve));
		await new Promise((resolve) => setImmediate(resolve));
	} finally {
		process.off("unhandledRejection", onOrphan);
	}
	return seen;
};

test("a failing format ask rejects its caller once and leaves no orphan rejection", async () => {
	requests = [];
	failing = true;
	const item = freshItem();
	let caught = 0;
	const orphans = await orphansOf(() =>
		item.fileExtension("HIGH").catch(() => {
			caught++;
		}),
	);
	expect(caught).toBe(1);
	expect(orphans).toEqual([]);
});

test("a failed format ask is forgotten: the next ask goes to the network again", async () => {
	requests = [];
	failing = true;
	const item = freshItem();
	await orphansOf(() => item.fileExtension("HIGH").catch(() => {}));
	const asked = requests.length;
	failing = false;
	expect(await item.fileExtension("HIGH")).toBe("m4a");
	expect(requests.length).toBeGreaterThan(asked);
});
