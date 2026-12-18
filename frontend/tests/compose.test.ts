// `build/compose.ts`: what it assembles from luna/ and lunar/, and the states it refuses instead of losing a
// change or keeping a replacement whose original moved on.
import { afterEach, beforeEach, expect, test } from "bun:test";
import { existsSync, mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join } from "node:path";
import { compose, digestOf, gitBlob, sources } from "../build/compose";

const KEPT = "render/src/kept.ts";
const REPLACED = "render/src/replaced.ts";
const PATCHED = "plugins/lib/src/patched.ts";

let root = "";
const write = (path: string, text: string) => {
	mkdirSync(dirname(join(root, path)), { recursive: true });
	writeFileSync(join(root, path), text);
};
const read = (path: string) => readFileSync(join(root, path), "utf-8");
// What build/sync.ts leaves: the digest follows the originals, `replaces` is what a person reviewed.
const pin = () => write("lunar/pin.json", JSON.stringify({ commits: {}, digest: digestOf(sources(join(root, "luna"))), replaces }));
let replaces: Record<string, string> = {};

beforeEach(() => {
	root = mkdtempSync(join(tmpdir(), "compose-"));
	write(`luna/${KEPT}`, "kept\n");
	write(`luna/${REPLACED}`, "original\n");
	write(`luna/${PATCHED}`, "one\ntwo\nthree\nfour\n");
	write(`lunar/files/${REPLACED}`, "replaced\n");
	write(`lunar/patches/${PATCHED}.patch`, "Global: x\n\n--- a/x\n+++ b/x\n@@ -2,2 +2,3 @@\n two\n-three\n+3\n+3.5\n");
	replaces = { [REPLACED]: gitBlob(Buffer.from("original\n")) };
	pin();
	compose(root);
});
afterEach(() => rmSync(root, { recursive: true, force: true }));

test("our file wins over the original, a patch changes it, the rest is the original", () => {
	expect([read(KEPT), read(REPLACED), read(PATCHED)]).toEqual(["kept\n", "replaced\n", "one\ntwo\n3\n3.5\nfour\n"]);
});

test("a generated file edited by hand is named and left as it is", () => {
	write(KEPT, "edited\n");

	expect(() => compose(root)).toThrow(KEPT);
	expect(read(KEPT)).toBe("edited\n");
});

test("a replacement whose original changed is named until someone reviews it", () => {
	write(`luna/${REPLACED}`, "original, fixed\n");
	pin();

	expect(() => compose(root)).toThrow(REPLACED);
});

test("a patch whose lines are not the original's is refused", () => {
	write(`luna/${PATCHED}`, "zero\none\ntwo\nthree\nfour\n");
	pin();

	expect(() => compose(root)).toThrow("does not apply");
});

test("an original edited in place is refused, and one dropped leaves the output", () => {
	write(`luna/${KEPT}`, "touched\n");
	expect(() => compose(root)).toThrow("never edited");

	rmSync(join(root, "luna", KEPT));
	pin();
	compose(root);
	expect(existsSync(join(root, KEPT))).toBe(false);
});
