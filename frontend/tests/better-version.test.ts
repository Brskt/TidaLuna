// `MediaItem.max`, what a plugin asks to swap a track for its best version. The better version can be
// published under another ISRC: only MusicBrainz links the two, and it answers 503 when busy.
import { afterEach, beforeEach, expect, mock, test } from "bun:test";

type Track = { id: number; title: string; isrc: string; duration: number; audioQuality: string; tags: string[] };
const CD: Track = { id: 120268, title: "Don't Panic", isrc: "GBAYE0000566", duration: 137, audioQuality: "LOSSLESS", tags: ["LOSSLESS"] };
const MASTER: Track = { ...CD, id: 68642260, isrc: "GBAYE1600166", tags: ["LOSSLESS", "HIRES_LOSSLESS"] };
const CATALOGUE = [CD, MASTER];

const asItem = ({ tags, ...item }: Track) => ({ type: "track", item: { ...item, mediaMetadata: { tags } } });
const state: any = {
	session: { clientId: "cid", countryCode: "NZ" },
	locale: { currentBundleName: "en-us" },
	playbackControls: {},
	content: { mediaItems: {} },
};
const listeners = new Set<() => void>();
const store = {
	getState: () => state,
	subscribe: (listener: () => void) => (listeners.add(listener), () => listeners.delete(listener)),
	// TIDAL's answer to a load: the item lands in the store under its id.
	dispatch: ({ type, payload }: any) => {
		const track = CATALOGUE.find(({ id }) => String(id) === String(payload?.id));
		if (type !== "content/LOAD_SINGLE_MEDIA_ITEM" || !track) return;
		state.content.mediaItems[track.id] = asItem(track);
		for (const listener of listeners) listener();
	},
};

const realIpc = await import("../src/ipc");
mock.module("../src/ipc", () => ({
	...realIpc,
	tidalFetch: async (url: string) => {
		const isrc = new URL(url).searchParams.get("filter[isrc]");
		const data = CATALOGUE.filter((track) => track.isrc === isrc).map(({ id, tags }) => ({ id: String(id), type: "tracks", attributes: { mediaTags: tags } }));
		return { ok: true, status: 200, statusText: "OK", headers: new Headers(), text: async () => JSON.stringify({ data, links: {} }) };
	},
}));

const { interceptors, buildActions } = await import("../render/src/exposeTidalInternals.patchAction");
const { requestCache } = await import("../render/src/requestCache");
const { BoundedCache } = await import("../render/src/helpers/BoundedCache");
const { SingleFlight } = await import("../render/src/helpers/SingleFlight");
const { unloadSet } = await import("../render/src/helpers/unloadSet");
const tracer: any = { withContext: () => () => undefined };
const trace: any = { err: tracer, warn: tracer, withSource: () => ({ trace }) };
mock.module("@luna/core", () => ({
	interceptors,
	buildActions,
	reduxStore: store,
	requestCache,
	BoundedCache,
	SingleFlight,
	unloadSet,
	LunaPlugin: { fromStack: () => undefined },
	findModuleProperty: () => undefined,
	findModuleByProperty: () => undefined,
	ReactiveStore: { getStore: () => ({ getReactive: async (_: string, initial: unknown) => initial }) },
}));
mock.module("../plugins/lib/src/index.safe", () => ({ libTrace: trace, unloads: new Set() }));
const { MediaItem } = await import("../plugins/lib/src/classes/MediaItem/MediaItem");

const RECORDING = { id: "rec", title: "Don’t Panic", length: 137053, isrcs: [CD.isrc, MASTER.isrc] };
const realFetch = globalThis.fetch;
let asked: string[] = [];
let busy = 0;

beforeEach(() => {
	state.content.mediaItems = { [CD.id]: asItem(CD) };
	asked = [];
	(globalThis as any).fetch = async (url: string) => {
		asked.push(url);
		if (busy-- > 0) return new Response("{}", { status: 503 });
		if (url.includes("/ws/2/isrc/")) return Response.json({ recordings: [RECORDING] });
		return Response.json({ ...RECORDING, releases: [{ "text-representation": { language: "eng" }, media: [{ tracks: [{ title: RECORDING.title }] }] }] });
	};
});
afterEach(() => void (globalThis.fetch = realFetch));

test("the better version is found under the ISRC only MusicBrainz knows, though it was busy", async () => {
	busy = 1;

	const item = await MediaItem.fromId(CD.id);
	const better = await item!.max();

	expect(String(better?.id)).toBe(String(MASTER.id));
	expect(asked.map((url) => new URL(url).pathname)).toEqual([`/ws/2/isrc/${CD.isrc}`, `/ws/2/isrc/${CD.isrc}`, "/ws/2/recording/rec"]);
});
