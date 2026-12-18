/**
 * Assembles render/ and plugins/ from luna/ and lunar/. Both outputs are git-ignored. For one path, in order:
 *   lunar/files/<path>          our file, instead of the original
 *   lunar/patches/<path>[.<n>-<name>].patch
 *                               the original with a small change, each on top of the one before: a fix
 *                               it could take too ("Global: ") or what only our app needs ("Host: ")
 *   luna/<path>                 TidaLuna at the commits lunar/pin.json names, never edited (build/sync.ts)
 * lunar/ holds only our changes to TidaLuna: the rest of this app's page code is src/.
 */
import { createHash } from "node:crypto";
import { existsSync, mkdirSync, readdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join, relative, sep } from "node:path";
import { fileURLToPath } from "node:url";

const GENERATED = ["render", "plugins"];
// Left in the output folders by older builds and package managers.
const NOT_SOURCE = new Set(["dist", "node_modules"]);

export type Pin = {
	/** Folder of luna/ -> commit it was copied from. */
	commits: Record<string, string>;
	/** Digest of every path and blob under luna/. */
	digest: string;
	/** Path of each file we replace -> git blob of the original it was written against. */
	replaces: Record<string, string>;
};

export type Files = Map<string, Buffer>;

export const gitBlob = (data: Buffer) => createHash("sha1").update(`blob ${data.length}\0`).update(data).digest("hex");

function read(root: string, dir: string): Files {
	const files: Files = new Map();
	const base = join(root, dir);
	if (!existsSync(base)) return files;
	for (const entry of readdirSync(base, { withFileTypes: true })) {
		const path = join(dir, entry.name);
		if (!entry.isDirectory()) files.set(relative(root, join(root, path)).split(sep).join("/"), readFileSync(join(root, path)));
		else if (!NOT_SOURCE.has(entry.name)) for (const [inner, data] of read(root, path)) files.set(inner, data);
	}
	return files;
}

export const sources = (root: string): Files => new Map(GENERATED.flatMap((dir) => [...read(root, dir)]));

export const digestOf = (files: Files): string => {
	const hash = createHash("sha1");
	for (const path of [...files.keys()].sort()) hash.update(`${gitBlob(files.get(path)!)} ${path}\n`);
	return hash.digest("hex");
};

/** Path a patch is for, and the order of those of one path: by name. */
export const patchedPath = (file: string) => file.replace(/(\.\d+-[\w-]+)?\.patch$/, "");
export const inOrder = (patches: Files) => [...patches].sort(([a], [b]) => (a < b ? -1 : 1));

/**
 * Applies a unified diff whose every context and removed line must be found where the diff says.
 * No offset and no fuzz: the original is pinned, a hunk that moved means the pin did.
 */
export function applyPatch(file: string, original: string, patch: string): string {
	// What tells a fix to offer from what only our app needs.
	if (!/^(Global|Host): /.test(patch)) throw new Error(`[luna] lunar/patches/${file} does not start with "Global: " or "Host: " and a reason`);
	const before = original.split("\n");
	const after: string[] = [];
	let at = 0;
	let hunks = 0;
	for (const line of patch.split("\n").slice(0, -1)) {
		const hunk = /^@@ -(\d+)(?:,(\d+))? \+\d+(?:,\d+)? @@/.exec(line);
		if (hunk) {
			hunks++;
			// A hunk that removes nothing and has no context names the line before it.
			const start = Number(hunk[1]) - (hunk[2] === "0" ? 0 : 1);
			if (start < at) throw new Error(`[luna] lunar/patches/${file}: hunks out of order`);
			after.push(...before.slice(at, start));
			at = start;
			continue;
		}
		if (hunks === 0) continue;
		const [kind, text] = [line[0], line.slice(1)];
		if (kind === "+") after.push(text);
		else if (kind === " " || kind === "-") {
			if (before[at] !== text) throw new Error(`[luna] lunar/patches/${file} does not apply: line ${at + 1} of the original is not\n  ${text}`);
			if (kind === " ") after.push(text);
			at++;
		} else throw new Error(`[luna] lunar/patches/${file}: unexpected line\n  ${line}`);
	}
	if (hunks === 0) throw new Error(`[luna] lunar/patches/${file} holds no change`);
	return [...after, ...before.slice(at)].join("\n");
}

function refuse(reason: string, lines: string[]): void {
	if (lines.length > 0) throw new Error(`[luna] ${reason}\n${lines.map((line) => `  ${line}`).join("\n")}`);
}

/** What render/ and plugins/ have to hold, or a throw naming the files that need a decision. */
function assemble(root: string): { wanted: Files; summary: string } {
	const pin: Pin = JSON.parse(readFileSync(join(root, "lunar/pin.json"), "utf-8"));
	const upstream = sources(join(root, "luna"));
	const replaced = sources(join(root, "lunar/files"));
	const patches = sources(join(root, "lunar/patches"));

	// Before the digest: after a change of commit, the files to review are the useful answer.
	const originalOf = (path: string) => (upstream.has(path) ? gitBlob(upstream.get(path)!) : undefined);
	const declared = new Set([...replaced.keys(), ...Object.keys(pin.replaces)]);
	refuse(
		"lunar/pin.json does not name the original these files replace. Review them, then set in it:",
		[...declared]
			.filter((path) => !replaced.has(path) || originalOf(path) !== pin.replaces[path])
			.map((path) => `"${path}": ${replaced.has(path) && originalOf(path) ? `"${originalOf(path)}"` : "(remove)"}`),
	);
	if (digestOf(upstream) !== pin.digest) throw new Error("[luna] luna/ is not what lunar/pin.json names: an original is never edited, its replacement goes in lunar/files");

	const wanted: Files = new Map(upstream);
	for (const [file, patch] of inOrder(patches)) {
		const path = patchedPath(file);
		if (replaced.has(path) || !upstream.has(path)) throw new Error(`[luna] lunar/patches/${file} has no original to apply to, or lunar/files replaces it`);
		wanted.set(path, Buffer.from(applyPatch(file, wanted.get(path)!.toString("utf-8"), patch.toString("utf-8"))));
	}
	for (const [path, data] of replaced) wanted.set(path, data);
	return { wanted, summary: `${wanted.size} files, ${replaced.size} replaced, ${patches.size} patched` };
}

export function compose(root: string): void {
	const { wanted, summary } = assemble(root);
	const manifestPath = join(root, "lunar/.generated.json");
	const written: Record<string, string> = existsSync(manifestPath) ? JSON.parse(readFileSync(manifestPath, "utf-8")) : {};
	const present = sources(root);
	refuse(
		"These files are generated and were added or edited by hand. Move the change to lunar/files:",
		[...present].filter(([path, data]) => gitBlob(data) !== written[path] && !wanted.get(path)?.equals(data)).map(([path]) => path),
	);

	for (const path of present.keys()) if (!wanted.has(path)) rmSync(join(root, path));
	for (const [path, data] of wanted) {
		if (present.get(path)?.equals(data)) continue;
		mkdirSync(dirname(join(root, path)), { recursive: true });
		writeFileSync(join(root, path), data);
	}
	writeFileSync(manifestPath, JSON.stringify(Object.fromEntries([...wanted].map(([path, data]) => [path, gitBlob(data)]))));
	console.log(`[luna] ${summary}`);
}

if (import.meta.main) compose(join(dirname(fileURLToPath(import.meta.url)), ".."));
