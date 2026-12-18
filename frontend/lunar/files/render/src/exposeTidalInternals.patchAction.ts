// The original wraps TIDAL's action creators: a plugin's interceptor hears every action built,
// whether a component dispatches it or a saga puts it, and an action a plugin builds itself is never
// heard. TIDAL's bundle gives no creator to wrap here. Both ways into the store are tapped
// instead (`exposeTidalInternals.ts`) and `buildActions` marks what it builds.

type Action = { type: string; payload?: unknown };
type Hooks = Record<string, Set<Function>>;
/** How an action reaches the store: a component's `dispatch`, or a saga's `put`. */
export type Rail = "dispatch" | "put";

// Built by a plugin: no plugin hears it, or one that cancels an action to send it again later would
// cancel its own.
const built = new WeakSet<object>();

/**
 * The creator of any action type: TIDAL adds types faster than a list of them is updated, and none can
 * be read off its bundle. Dispatching what it returns reaches no plugin's interceptor.
 */
export const buildActions: Record<string, (payload?: unknown) => Action> = new Proxy(
	{},
	{
		get: (_, type) => {
			if (typeof type !== "string") return undefined;
			return (payload?: unknown) => {
				const action = { type, payload };
				built.add(action);
				return action;
			};
		},
	},
);

/** The plugins' hooks, on both rails. One that returns `true` cancels the action. */
export const interceptors: Hooks = {};

/**
 * The page's own hooks, which carry an action to Rust. Apart from the plugins': they also run for an
 * action a plugin built, and each names its rail, TIDAL putting by itself some types (SEEK, PLAY)
 * that would reach Rust twice.
 */
export const bridgeHooks: Record<Rail, Hooks> = { dispatch: {}, put: {} };

// Told to the plugins by the page (`deliver`, `controllers/playback.ts`) from what Rust plays: TIDAL's
// own put of these is the same event again.
const TOLD_BY_THE_PAGE: ReadonlySet<string> = new Set(["playbackControls/MEDIA_PRODUCT_TRANSITION", "playbackControls/SET_PLAYBACK_STATE"]);

// Every hook runs, even after one that cancels.
function run(hooks: Set<Function> | undefined, payload: unknown, type: string): boolean {
	let cancelled = false;
	const failed = (err: unknown) => console.error(`[luna:redux] Interceptor error for ${type}:`, err);
	for (const hook of hooks ?? []) {
		try {
			const result = hook(payload, type);
			if (result === true) cancelled = true;
			else if (result instanceof Promise) result.catch(failed);
		} catch (err) {
			failed(err);
		}
	}
	return cancelled;
}

/**
 * Runs the hooks of an action on its way to the store; true when one cancelled it. The plugins go
 * first: Rust is told only what the store will receive.
 */
export function intercepted(action: Action | undefined, rail: Rail): boolean {
	if (!action?.type) return false;
	const { type, payload } = action;
	const heard = !built.has(action) && !(rail === "put" && TOLD_BY_THE_PAGE.has(type));
	if (heard && run(interceptors[type], payload, type)) return true;
	return run(bridgeHooks[rail][type], payload !== undefined ? payload : action, type);
}

/** Tells the plugins of an action and keeps it out of TIDAL's store, whose reducers already counted it. */
export function deliver(action: Action): boolean {
	return run(interceptors[action.type], action.payload, action.type);
}
