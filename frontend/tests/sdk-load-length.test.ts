// The SDK's load() takes the first `mediaduration` it hears for the length of its track. Quick Nexts
// let the length of a skipped track, already on its way from Rust, land after the next load was asked.

import { beforeEach, expect, mock, test } from "bun:test";
import { bootStubs } from "./helpers/boot-stubs";

// The product the SDK's next load is for.
let loading = "";
mock.module("../plugins/lib/src/redux/store", () => ({
	store: {
		getState: () => ({
			playQueue: { currentIndex: 0, elements: [] },
			playbackControls: { mediaProduct: { productId: loading } },
		}),
		dispatch: () => {},
		subscribe: () => () => {},
	},
}));
bootStubs();

await import("../src/index");
const { createNativePlayerComponent } = await import("../src/controllers/player");

const push = (events: unknown[]) => (window as any).__TIDALUNAR_PLAYER_PUSH__(events);
let sdk: any;
let heard: unknown[] = [];

beforeEach(() => {
	heard = [];
	const component = createNativePlayerComponent();
	(window as any).NativePlayerComponent = component;
	sdk = component.Player();
	sdk.addEventListener("mediaduration", (e: { target: unknown }) => heard.push(e.target));
});

const load = (product: string) => {
	loading = product;
	sdk.load(`https://cdn.invalid/media/${product}.flac`, "flac", "");
};

test("the length of a skipped track does not answer the load that replaced it", () => {
	load("9401");
	load("9402");
	push([{ t: "duration", v: 261, seq: 1, product: "9401" }]);
	expect(heard).toEqual([]);

	push([{ t: "duration", v: 207, seq: 2, product: "9402" }]);
	expect(heard).toEqual([207]);
});

test("with no load waiting, the track Rust moved on to gives its length", () => {
	load("9403");
	push([{ t: "duration", v: 225, seq: 1, product: "9403" }]);

	push([{ t: "duration", v: 261, seq: 2, product: "9404" }]);
	expect(heard).toEqual([225, 261]);
});
