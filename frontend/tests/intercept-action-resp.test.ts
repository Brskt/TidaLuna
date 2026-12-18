// What a call to `interceptActionResp` leaves in its caller's unloads once it settles: a plugin that
// lives for the whole session would keep every leftover, one per call.
import { expect, mock, test } from "bun:test";

const { buildActions, interceptors, deliver } = await import("../render/src/exposeTidalInternals.patchAction");
const { unloadSet } = await import("../render/src/helpers/unloadSet");
mock.module("@luna/core", () => ({ buildActions, interceptors, unloadSet }));
const { safeTimeout } = await import("../plugins/lib/src/helpers/safeTimeout");
mock.module("../plugins/lib/src/helpers", () => ({ safeTimeout }));
const { interceptActionResp } = await import("../plugins/lib/src/redux/interceptActionResp");

const SEEK = "playbackControls/SEEK";
const PLAY = "playbackControls/PLAY";

test("the intercept that answers leaves the caller's unloads with the rest", async () => {
	const unloads = new Set<() => unknown>();
	const response = interceptActionResp(() => deliver({ type: SEEK, payload: 42 }), unloads, [SEEK], [PLAY]);

	expect(await response).toBe(42);
	expect([...unloads].map((unload) => (unload as { source?: string }).source)).toEqual([]);
	expect(interceptors).toEqual({});
});
