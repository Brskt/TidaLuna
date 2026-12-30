// The track that could not start for lack of network, and when TIDAL is asked for it again.
import { sendIpc } from "./ipc";

const WINDOW_MS = 5 * 60_000;
// Bounds a failure the network is not behind: Rust answers at once then, and each retry fails anew.
const MAX_RETRIES = 3;
// TIDAL's own error for a request that got no answer. Its banner's text is the `errorId`.
const NO_ANSWER = { errorId: "PENetwork", errorCode: "NPBI0" };
// TIDAL's `playQueue.repeatMode`.
const REPEAT_ALL = 1;
const REPEAT_ONE = 2;

type Entry = { uid: unknown; mediaItemId: unknown };
// `announcement`: the page's count when it failed. `cleared`: the loss notice took TIDAL's red banner away.
type LoadFailure = {
	uid: unknown;
	product: string;
	announcement: number;
	at: number;
	retries: number;
	waiting: boolean;
	cleared: boolean;
};

type Controls = { desiredPlaybackState?: unknown; playbackState?: unknown } | undefined;

/** The same entry failing again keeps its first date and its count, which is what ends the retries. */
const noteFailure = (failure: LoadFailure | null, entry: Entry, announcement: number, now: number): LoadFailure => {
	const { at, retries } = failure !== null && failure.uid === entry.uid ? failure : { at: now, retries: 0 };
	return { uid: entry.uid, product: String(entry.mediaItemId), announcement, at, retries, waiting: true, cleared: false };
};

const retriesLeft = (failure: LoadFailure, now: number): boolean => failure.retries < MAX_RETRIES && now - failure.at < WINDOW_MS;

/** Whether the listener still wants the entry that failed, and it has retries left. */
const retryDue = (failure: LoadFailure, uid: unknown, controls: Controls, now: number): boolean =>
	failure.waiting &&
	failure.uid === uid &&
	retriesLeft(failure, now) &&
	controls?.desiredPlaybackState === "PLAYING" &&
	controls.playbackState !== "PLAYING";

/** The entry TIDAL's own automatic progression takes after `index`. */
const nextIndex = (index: number, length: number, repeatMode: unknown): number =>
	repeatMode === REPEAT_ONE ? index : repeatMode === REPEAT_ALL && index === length - 1 ? 0 : index + 1;

export function createNetworkRetry(page: {
	store: () => { getState: () => any; dispatch: (action: unknown) => void };
	castOwns: () => boolean;
	// What Rust holds is not the track on screen, and must not be heard under its name. `ofSdk`: the
	// request that failed is the SDK's, and can be one the listener left for a load now under way.
	holdStale: (productId: string, ofSdk: boolean) => void;
	// Whether Rust has this track in its player, playing or paused.
	holds: (productId: string) => boolean;
	replaySelfLoad: (productId: string) => void;
	// How many tracks TIDAL has announced to this page.
	announcement: () => number;
	// The SDK keeps a preload that failed, and answers a load of the same track with that failure.
	dropPreload: () => void;
}) {
	let failure: LoadFailure | null = null;
	let expiry: ReturnType<typeof setTimeout> | undefined;
	// The entry Rust is leaving for its staged next. TIDAL's queue leaves it once that track plays.
	let leaving: unknown;
	let moving = false;
	const current = () => {
		const state = page.store().getState();
		const index: number = state.playQueue?.currentIndex;
		return { index, entry: state.playQueue?.elements?.[index], controls: state.playbackControls as Controls };
	};
	const clearBanner = () => page.store().dispatch({ type: "message/CLEAR_MESSAGES_BY_MESSAGE", payload: { message: NO_ANSWER.errorId } });
	const raiseError = () => page.store().dispatch({ type: "player/ERROR", payload: NO_ANSWER });
	const setState = (payload: string) => page.store().dispatch({ type: "playbackControls/SET_PLAYBACK_STATE", payload });
	// The spinner ends with the wait: TIDAL then writes the pause by itself.
	const expire = () => {
		const { entry, controls } = current();
		if (!failure?.waiting || entry?.uid !== failure.uid || controls?.playbackState !== "STALLED" || page.castOwns()) return;
		if (failure.cleared) raiseError();
		setState("NOT_PLAYING");
	};
	// The play queue's own click on its current row: TIDAL loads the entry and plays it.
	const load = (index: number, productId: string) => {
		clearBanner();
		page.replaySelfLoad(productId);
		page.dropPreload();
		moving = true;
		try {
			page.store().dispatch({ type: "playQueue/MOVE_TO", payload: index });
		} finally {
			moving = false;
		}
	};
	const arm = (ofSdk: boolean) => {
		const { entry, controls } = current();
		if (page.castOwns() || entry?.uid === undefined) return;
		const now = performance.now();
		failure = noteFailure(failure, entry, page.announcement(), now);
		// TIDAL writes a pause of its own once nothing has played for 1 s, which would read as the
		// listener's. STALLED holds it off, and leaves the transport keys pausing.
		const waits = retriesLeft(failure, now);
		if (controls?.desiredPlaybackState === "PLAYING") setState(waits ? "STALLED" : "NOT_PLAYING");
		clearTimeout(expiry);
		if (waits) expiry = setTimeout(expire, failure.at + WINDOW_MS - now);
		page.holdStale(String(entry.mediaItemId), ofSdk);
		sendIpc("player.network_failed");
	};
	// A next that could not start becomes the current entry, which every retry reads. False: there is none.
	const moveOn = (product: unknown): boolean => {
		const from = leaving;
		leaving = undefined;
		const { index, entry } = current();
		// The finished track failing its own load again is no failure of the next one.
		if (from === undefined || entry?.uid !== from || product === String(entry.mediaItemId) || page.castOwns()) return true;
		const queue = page.store().getState().playQueue;
		const next = nextIndex(index, queue.elements.length, queue.repeatMode);
		if (next >= queue.elements.length) return false;
		// The SDK still awaits its own change to that track, and would take the next length for it.
		page.dropPreload();
		if (next !== index) page.store().dispatch({ type: "playQueue/SET_CURRENT_INDEX", payload: next });
		return true;
	};
	return {
		/** Rust's track ended with a next staged, which it now loads by itself. */
		advancing(): void {
			leaving = current().entry?.uid;
		},
		/** `player/ERROR`: only the SDK's request that got no answer is the network's. */
		failed(error: { errorId?: unknown; errorCode?: unknown } | undefined): void {
			if (error?.errorId !== NO_ANSWER.errorId || error.errorCode !== NO_ANSWER.errorCode) return;
			const { entry, controls } = current();
			// Playing: the failure is a load the listener has left. Held by Rust: only the SDK's stream has
			// expired, and a load would start the track over.
			if (controls?.playbackState !== "PLAYING" && !page.holds(String(entry?.mediaItemId))) arm(true);
		},
		/** Rust, or this page's own request, got no answer for the track on screen: TIDAL is told as if
		 * the request were its own. */
		unanswered(product?: unknown): void {
			// Nothing follows the finished track, which is not to be played again.
			if (!moveOn(product)) return;
			raiseError();
			arm(false);
		},
		/** Rust holds `product`. An output change names the track before the failed one again: the wait
		 * goes on. */
		loaded(product?: string): void {
			leaving = undefined;
			if (failure !== null && product !== undefined && product !== failure.product && current().entry?.uid === failure.uid) return;
			failure = null;
		},
		/** The listener went back into the finished track: a next that fails no longer moves the queue. */
		stays(): void {
			leaving = undefined;
		},
		/** TIDAL starts a load of `product` the listener asked for. It announces no track it already has, and
		 * only an announcement makes this page load one: the failed track is loaded here again. */
		picked(product: string): void {
			if (!failure?.waiting || failure.product !== product || failure.announcement !== page.announcement() || page.castOwns()) return;
			failure = null;
			page.replaySelfLoad(product);
			page.dropPreload();
		},
		/** TIDAL turns repeat one off for a listener's pick, which a retry's `MOVE_TO` is not. */
		keepsRepeat: (): boolean => moving,
		/** The loss notice says why: TIDAL's red banner for the same failure goes. */
		offline(): void {
			if (!failure?.waiting) return;
			clearBanner();
			failure = { ...failure, cleared: true };
		},
		// Under a cast, a move of the queue would be the controller's to play.
		online(): void {
			const { index, entry, controls } = current();
			if (page.castOwns() || failure === null || !retryDue(failure, entry?.uid, controls, performance.now())) return;
			failure = { ...failure, retries: failure.retries + 1, waiting: false };
			load(index, String(entry.mediaItemId));
		},
		/** The listener's Play on the entry that failed: a resume would play the track before it. */
		play(): boolean {
			if (failure === null || page.castOwns()) return false;
			const { index, entry } = current();
			if (entry?.uid !== failure.uid) return false;
			failure = null;
			// The Play itself is cancelled. Without this, a load failing at once finds a paused transport.
			setState("STALLED");
			load(index, String(entry.mediaItemId));
			return true;
		},
	};
}
