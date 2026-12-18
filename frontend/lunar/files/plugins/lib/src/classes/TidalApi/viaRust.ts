import { sleep } from "@inrixia/helpers";

import { tidalFetch } from "../../../../../src/ipc";

// What a Response refuses a body for.
const BODILESS = new Set([204, 205, 304]);
const retryDelayMs = 500;

/** The credentials its client asks for: it wants a token that is not empty, `viaRust` removes it. */
export const noCredentials = { bus: () => {}, getCredentials: async () => ({ token: "held by Rust" }) };

type Write = <T>(url: string, send: () => Promise<T>) => Promise<T>;
type Client = { use(middleware: { onRequest(options: { request: Request }): Promise<Response> }): void };

/**
 * Sends every request of `@tidal-music/api`'s client through Rust, which adds the session's token. The
 * client's own fetch is never reached, nor its retries: a GET is asked once more here, as the
 * original configures it. A write goes through `write`: the page's fetch hook never sees it.
 */
export function viaRust<C extends Client>(client: C, write: Write = (_, send) => send()): C {
	client.use({
		onRequest: async ({ request }) => {
			const headers = new Headers(request.headers);
			// Rust leaves an authorization it is given as it is.
			headers.delete("authorization");
			const body = (await request.text()) || undefined;
			const send = () => tidalFetch(request.url, { method: request.method, headers: Object.fromEntries(headers), body });

			let res = await (request.method === "GET" ? send() : write(request.url, send));
			if (request.method === "GET" && (res.status === 429 || res.status >= 500)) {
				await sleep(retryDelayMs);
				res = await send();
			}
			const { status, statusText, headers: received } = res;
			return new Response(BODILESS.has(status) ? null : await res.text(), { status, statusText, headers: received });
		},
	});
	return client;
}
