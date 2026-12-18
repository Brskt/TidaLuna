import { AnswerCache } from "./helpers/AnswerCache";
import { SingleFlight } from "./helpers/SingleFlight";
import type { LunaUnloads } from "./helpers/unloadSet";

/** The original's rule. Its cache also answers TIDAL's own requests, ours only Luna's: `pattern` and `maxAgeMs` are read. */
export type RequestCacheRule = {
	pattern: RegExp;
	extraUrls?: (url: URL, value: unknown) => (string | URL)[];
	swr?: true;
	maxAgeMs?: number;
	respond?: (value: unknown, headers: Headers) => unknown;
};

const rules = new Set<RequestCacheRule>();
/** The least recently used answers are dropped past this */
const maxAnswers = 10_000;
const kept = new AnswerCache<unknown>(maxAnswers);
const running = new SingleFlight<unknown>();

// Parts of a path or query value that name an item (numeric, uuid and hex mix ids), they have a digit unlike v1 or playlists.
// A part is also split on `:`, which TIDAL's `trn:playlist:<uuid>` names put around the id.
const idLike = /^(?=.*\d)[\w-]{3,}$/;
const idsIn = (part: string) => part.split(":").filter((id) => idLike.test(id));
/** Forgets every answer mentioning an item a write to `url` changes, e.g. a playlist on edit, a user's collection on (un)favorite */
const forgetChangedBy = (url: URL) => {
	if (url.hostname !== "tidal.com" && !url.hostname.endsWith(".tidal.com")) return;
	const ids: string[] = [];
	for (const part of url.pathname.split("/")) ids.push(...idsIn(part));
	for (const value of url.searchParams.values()) for (const part of value.split(",")) ids.push(...idsIn(part));
	if (ids.length !== 0) kept.forget((key) => ids.some((id) => key.includes(id)));
};

/**
 * Answers shared by every caller of one url. One a rule gives an age to is shared while it is on its
 * way and never kept: it carries signed stream urls, and one near its end stops a track midway.
 */
export const requestCache = {
	register(unloads: LunaUnloads, rule: RequestCacheRule): void {
		rules.add(rule);
		unloads.add(() => rules.delete(rule));
	},
	clear(): void {
		kept.clear();
	},
	/** How many answers are kept */
	stats() {
		return { entries: kept.size };
	},
	/**
	 * Sends a write Luna makes itself and forgets what it changes, before and after: nothing read while
	 * it is on its way stays kept. The page's own writes reach `forgetChangedBy` through the early runtime.
	 */
	async write<T>(url: string, send: () => Promise<T>): Promise<T> {
		const written = new URL(url);
		forgetChangedBy(written);
		try {
			return await send();
		} finally {
			forgetChangedBy(written);
		}
	},
	get<T>(url: string, fetcher: () => Promise<T | undefined>): Promise<T | undefined> {
		const expires = [...rules].some((rule) => rule.maxAgeMs !== undefined && rule.pattern.test(url));
		return (expires ? running.run(url, fetcher) : kept.get(url, fetcher)) as Promise<T | undefined>;
	},
};

// `window.fetch` is pinned and ignores a wrapper: the early runtime hands the page's writes over.
type WriteTap = (observer: (url: string, settled: Promise<void>) => void) => boolean;
(<{ __lunaFetchWriteTapInstall?: WriteTap }>(<unknown>globalThis)).__lunaFetchWriteTapInstall?.((url, settled) => {
	const written = new URL(url, location.href);
	forgetChangedBy(written);
	settled.then(() => forgetChangedBy(written));
});
