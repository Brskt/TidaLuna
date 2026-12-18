// Tests `early-src/native_scroll.ts`, built the way esbuild.config.ts builds it. TIDAL's rewritten
// OverlayScrollbars hook calls the pinned slot and keeps the instance only if the library's own
// `valid` accepts it: a stub that stops passing it would fall back to nothing, silently.

import { expect, test } from "bun:test";
import { build } from "esbuild";
import { resolve } from "path";
import { earlyScriptOptions } from "../build/earlyScripts";
import { runFragment } from "./helpers/early-runtime";

const root = resolve(import.meta.dir, "..");
const built = await build({ ...earlyScriptOptions(root), outdir: "/virtual", write: false });
const source = built.outputFiles.find((file) => file.path.endsWith("/native_scroll.js"))!.text;

type Instance = { elements(): { target: unknown; viewport: unknown } };
type Slot = { __lunaNativeScroll: (target: Element) => Instance };

// A fresh global per test: the script pins its slot for good.
const load = (): Slot => {
	const globalThis = {} as Slot;
	runFragment(source, { globalThis });
	return globalThis;
};

test("a plugin cannot take the slot the rewritten hook calls", () => {
	const slot = load();
	const stub = slot.__lunaNativeScroll;
	expect(typeof stub).toBe("function");
	expect(() => ((slot as { __lunaNativeScroll: unknown }).__lunaNativeScroll = () => {})).toThrow();
	expect(() => Object.defineProperty(slot, "__lunaNativeScroll", { value: () => {} })).toThrow();
	expect(() => delete (slot as { __lunaNativeScroll?: unknown }).__lunaNativeScroll).toThrow();
	expect(slot.__lunaNativeScroll).toBe(stub);
});

test("the instance passes the library's own validity test", () => {
	// overlayscrollbars' `valid`: `elements` is a function whose result holds an HTMLElement `target`.
	const host = document.createElement("div");
	const instance = load().__lunaNativeScroll(host);
	expect(typeof instance.elements).toBe("function");
	const elements = instance.elements();
	expect(elements.target).toBeInstanceOf(HTMLElement);
	expect(elements.viewport).toBe(host);
});
