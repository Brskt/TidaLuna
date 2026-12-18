// What a plugin's `redux.intercept` hears of TIDAL's actions, through the real tap of each rail, and
// what becomes of an action it cancels.
import { beforeEach, expect, mock, test } from "bun:test";
import { readFileSync } from "node:fs";

type Action = { type: string; payload?: unknown };

const NEXT = "playQueue/MOVE_NEXT";
const TRANSITION = "playbackControls/MEDIA_PRODUCT_TRANSITION";
const STATE = "playbackControls/SET_PLAYBACK_STATE";

const received: Action[] = [];
const toStore = (action: Action) => (received.push(action), action);
const tidalStore = { getState: () => ({}), subscribe: () => () => {}, dispatch: toStore };

// A saga's `put`, as the rewritten PUT runner calls it: with the store's own dispatch.
new Function(readFileSync(new URL("../early-runtime/saga_put.js", import.meta.url), "utf-8"))();
const component = (action: Action) => tidalStore.dispatch(action);
const saga = (action: Action) => (globalThis as any).__lunaSagaPut(action, toStore);

const { buildActions, interceptors, bridgeHooks } = await import("../render/src/exposeTidalInternals.patchAction");
mock.module("@luna/core", () => ({ buildActions, interceptors, reduxStore: tidalStore }));
const { intercept } = await import("../plugins/lib/src/redux/intercept");
const { actions } = await import("../plugins/lib/src/redux/actions");

const root = document.createElement("div");
root.id = "root";
(root as any).__reactFiber$test = { memoizedProps: { store: tidalStore } };
document.body.append(root);
(window as any).NativePlayerComponent = {};
const { initTidalInternals } = await import("../render/src/exposeTidalInternals");
await initTidalInternals();

beforeEach(() => {
	received.length = 0;
	for (const hooks of [interceptors, bridgeHooks.dispatch, bridgeHooks.put]) for (const type of Object.keys(hooks)) delete hooks[type];
});

test("a plugin hears an action a saga puts and one a component dispatches, once each", () => {
	const heard: unknown[] = [];
	intercept("playQueue/ADD_NOW", new Set(), (payload) => void heard.push(payload));

	saga({ type: "playQueue/ADD_NOW", payload: "put" });
	component({ type: "playQueue/ADD_NOW", payload: "dispatched" });

	expect(heard).toEqual(["put", "dispatched"]);
	expect(received).toHaveLength(2);
});

test("a transition and a playback state TIDAL puts are left to the page, which tells the plugins itself", () => {
	const heard: string[] = [];
	intercept([TRANSITION, STATE], new Set(), (_, type) => void heard.push(type));

	saga({ type: TRANSITION, payload: {} });
	saga({ type: STATE, payload: "PLAYING" });

	expect(heard).toEqual([]);
	expect(received.map((a) => a.type)).toEqual([TRANSITION, STATE]);
});

test("a Next a plugin holds back moves the queue once, when the plugin sends it, and Rust is told of that one", () => {
	let held = 0;
	const told: string[] = [];
	intercept(NEXT, new Set(), () => {
		held++;
		return true;
	});
	for (const rail of ["dispatch", "put"] as const) bridgeHooks[rail][NEXT] = new Set([() => void told.push(rail)]);

	saga({ type: NEXT });
	expect(received).toEqual([]);
	expect(told).toEqual([]);

	actions[NEXT](undefined as never);

	expect(received.map((a) => a.type)).toEqual([NEXT]);
	expect(told).toEqual(["dispatch"]);
	expect(held).toBe(1);
});
