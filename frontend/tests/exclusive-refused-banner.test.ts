// Tests for the player bridge in `src/index.ts` when an output refuses exclusive mode: Rust plays the
// track on in shared output, and the listener has to be told why the switch went off.

import { expect, mock, test } from "bun:test";
import { bootStubs } from "./helpers/boot-stubs";

type Action = { type: string; payload?: any };

let mode = "exclusive";
let banners: { category: string }[] = [];

// TIDAL's own rule: a playback that starts clears every "PLAYBACK" banner.
const dispatch = (action: Action) => {
	if (action.type === "player/SET_DEVICE_MODE") mode = action.payload;
	if (action.type === "message/MESSAGE_ERROR") banners.push(action.payload);
	if (action.type === "playbackControls/SET_PLAYBACK_STATE" && action.payload === "PLAYING")
		banners = banners.filter((banner) => banner.category !== "PLAYBACK");
};

mock.module("../plugins/lib/src/redux/store", () => ({
	store: {
		getState: () => ({ playQueue: { currentIndex: 0, elements: [] }, playbackControls: {} }),
		dispatch,
		subscribe: () => () => {},
	},
}));
bootStubs();

await import("../src/index");

test("the refusal of exclusive mode still says why once the track plays on in shared", () => {
	(window as any).NativePlayerComponent = { trigger: () => {} };
	(window as any).nativeInterface.playback = { loadOwner: () => "foreign" };

	for (const event of ["deviceexclusivemodenotallowed", "deviceexclusiveinitfailed"]) {
		mode = "exclusive";
		banners = [];

		(window as any).__TIDALUNAR_PLAYER_PUSH__([{ t: event }]);
		dispatch({ type: "playbackControls/SET_PLAYBACK_STATE", payload: "PLAYING" });

		expect(mode).toBe("shared");
		expect(banners).toHaveLength(1);
	}
});
