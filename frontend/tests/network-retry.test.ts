// Tests `src/network-retry.ts`: the track that could not start offline is asked for again only while
// the listener still wants it, and never in a loop.

import { beforeEach, expect, spyOn, test } from "bun:test";
import { createNetworkRetry } from "../src/network-retry";

const NO_ANSWER = { errorId: "PENetwork", errorCode: "NPBI0" };
let state: any;
let dispatched: any[];

beforeEach(() => {
	dispatched = [];
	state = {
		playQueue: { currentIndex: 0, elements: [{ uid: "a", mediaItemId: 1 }, { uid: "b", mediaItemId: 2 }] },
		playbackControls: { playbackState: "STALLED", desiredPlaybackState: "PLAYING" },
	};
});

let cast = false;
const retry = () =>
	createNetworkRetry({
		store: () => ({ getState: () => state, dispatch: (a: any) => void dispatched.push(a) }),
		castOwns: () => cast,
		holdStale: () => {},
		holds: () => false,
		replaySelfLoad: () => {},
		announcement: () => 0,
		dropPreload: () => void dispatched.push({ type: "dropPreload" }),
	});
const states = () => dispatched.filter((a) => a.type === "playbackControls/SET_PLAYBACK_STATE").map((a) => a.payload);
const asked = () => dispatched.filter((a) => a.type === "playQueue/MOVE_TO").length;

// At the end of a track TIDAL reads NOT_PLAYING, and writes a pause itself 1 s later unless it reads STALLED.
test("a track that could not follow the one that ended waits, and its failed preload is dropped first", () => {
	state.playbackControls.playbackState = "NOT_PLAYING";
	const r = retry();
	r.failed(NO_ANSWER);
	expect(states()).toEqual(["STALLED"]);

	r.online();
	expect(dispatched.slice(-2).map((a) => a.type)).toEqual(["dropPreload", "playQueue/MOVE_TO"]);
});

// The SDK took the track from its preload and reads PLAYING, with nothing in Rust to play.
test("the page's own unanswered request waits like the SDK's, whatever the SDK reads", () => {
	state.playbackControls.playbackState = "PLAYING";
	const r = retry();
	r.failed(NO_ANSWER);
	expect(dispatched).toEqual([]);

	r.unanswered();
	expect(dispatched.map((a) => a.type)).toEqual(["player/ERROR", "playbackControls/SET_PLAYBACK_STATE"]);
});

test("nothing starts that the listener no longer wants", () => {
	const changes: [string, () => void][] = [
		["paused or stopped", () => (state.playbackControls.desiredPlaybackState = "NOT_PLAYING")],
		["another entry", () => (state.playQueue.currentIndex = 1)],
		["already playing", () => (state.playbackControls.playbackState = "PLAYING")],
	];
	for (const [name, change] of changes) {
		const r = retry();
		state.playQueue.currentIndex = 0;
		state.playbackControls = { playbackState: "STALLED", desiredPlaybackState: "PLAYING" };
		dispatched = [];
		r.failed(NO_ANSWER);
		change();
		r.online();

		expect(asked(), name).toBe(0);
	}
});

test("a cast started since the failure is not moved by the return, nor by a Play", () => {
	const r = retry();
	r.failed(NO_ANSWER);
	cast = true;
	r.online();

	expect(r.play()).toBe(false);
	expect(asked()).toBe(0);
	cast = false;
});

test("a failure the network is not behind stops being retried", () => {
	const r = retry();
	for (let i = 0; i < 10; i++) {
		r.failed(NO_ANSWER);
		r.online();
	}

	expect(asked()).toBe(3);
});

test("five minutes end the retries, and a later failure of the same entry does not reopen them", () => {
	let now = 0;
	const clock = spyOn(performance, "now").mockImplementation(() => now);
	const r = retry();
	r.failed(NO_ANSWER);
	now = 301_000;
	r.online();
	r.failed(NO_ANSWER);
	r.online();
	clock.mockRestore();

	expect(asked()).toBe(0);
});
