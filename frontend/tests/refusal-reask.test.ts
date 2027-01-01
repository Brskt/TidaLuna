// Tests for the `playbackControls/PREFILL_MEDIA_PRODUCT_TRANSITION` interceptor in `src/index.ts`.
//
// TIDAL puts that action at the start of every load it begins, naming the product. A product this
// page refused that TIDAL starts loading again is the listener asking for it again. The SDK's own
// retries of a request it could not get answered put nothing, and are not an ask.

import { afterEach, beforeEach, expect, mock, test } from "bun:test";
import { bootStubs, initSettled } from "./helpers/boot-stubs";

type Dispatch = { type: string; payload?: unknown };

const PREFILL = "playbackControls/PREFILL_MEDIA_PRODUCT_TRANSITION";

let current = "";

const { bridgeHooks } = await import("../render/src/exposeTidalInternals.patchAction");
mock.module("../plugins/lib/src/redux/store", () => ({
	store: {
		getState: () => ({ playQueue: { currentIndex: 0, elements: [] }, playbackControls: { mediaProduct: { productId: current } } }),
		dispatch: (a: Dispatch) => {
			for (const cb of bridgeHooks.dispatch[a.type] ?? []) cb((a as any).payload, a.type);
		},
		subscribe: () => () => {},
	},
}));
bootStubs();

await import("../src/index");
const { forgetRefusal, refusePlayback } = await import("../src/refuse-playback");
await initSettled();

let replays = 0;
let loads: string[] = [];

const prefill = (productId: unknown) => {
	for (const cb of bridgeHooks.put[PREFILL] ?? []) cb({ mediaProduct: { productId }, playbackContext: { actualDuration: 0 } }, PREFILL);
};

beforeEach(() => {
	replays = 0;
	loads = [];
	current = "";
	(window as any).nativeInterface = { playback: { replaySelfLoad: () => void replays++, loadsAgain: (id: string) => void loads.push(id) } };
});

afterEach(() => forgetRefusal(""));

const refused = (productId: string) => {
	current = productId;
	refusePlayback("could not load", productId);
};

test("the refused product loaded again by TIDAL is asked for again, once", () => {
	refused("9301");

	prefill("9301");
	prefill("9301");

	expect(replays).toBe(1);
});

test("a prefill asks for a refused product again only when it names that product", () => {
	for (const [what, steps, expected] of [
		[
			"nothing refused, nothing asked for; nor for a product another refusal does not name",
			() => {
				prefill("9304");
				refused("9302");
				prefill("9303");
			},
			0,
		],
		[
			"a prefill that names no product",
			() => {
				refused("9305");
				for (const payload of [undefined, {}, { mediaProduct: {} }, { mediaProduct: { productId: undefined } }]) {
					for (const cb of bridgeHooks.put[PREFILL] ?? []) cb(payload, PREFILL);
				}
			},
			0,
		],
		[
			"a product id TIDAL holds as a number",
			() => {
				refused("9306");
				prefill(9306);
			},
			1,
		],
	] as const) {
		forgetRefusal("");
		replays = 0;
		current = "";
		steps();
		expect(replays, what).toBe(expected);
	}
});

test("a load TIDAL starts is told to the page", () => {
	prefill("9307");
	expect(loads).toEqual(["9307"]);
});
