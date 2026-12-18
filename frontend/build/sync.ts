/**
 * Copies one folder of TidaLuna into luna/ at a commit, its tests left out, and lists what has to be reviewed.
 *   git fetch upstream
 *   bun build/sync.ts plugins/lib <commit>
 * The commit is read from this repository's objects. Nothing of lunar/files or lunar/patches is
 * touched: build/compose.ts refuses to assemble until each listed file is settled.
 */
import { spawnSync } from "node:child_process";
import { existsSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { dirname, join } from "node:path";
import { fileURLToPath } from "node:url";
import { applyPatch, digestOf, gitBlob, inOrder, patchedPath, sources, type Pin } from "./compose";

const root = join(dirname(fileURLToPath(import.meta.url)), "..");
const upstreamDir = join(root, "luna");
// Its tests need its vitest setup, which this app does not have: nothing here runs them.
const isTest = (path: string) => /\.test\.[cm]?[jt]sx?$/.test(path);

function git(...args: string[]): Buffer {
	const run = spawnSync("git", args, { cwd: root, maxBuffer: 1 << 28 });
	if (run.status !== 0) throw new Error(`git ${args.join(" ")}: ${run.stderr}`);
	return run.stdout;
}

const pin: Pin = JSON.parse(readFileSync(join(root, "lunar/pin.json"), "utf-8"));
const [dir, revision] = process.argv.slice(2);
if (dir === undefined || revision === undefined || pin.commits[dir] === undefined) {
	console.error(`usage: bun build/sync.ts <folder> <commit>\nfolders: ${Object.keys(pin.commits).join(", ")}`);
	process.exit(2);
}

const commit = git("rev-parse", "--verify", `${revision}^{commit}`).toString().trim();
const previous = pin.commits[dir];
const before = sources(upstreamDir);

rmSync(join(upstreamDir, dir), { recursive: true, force: true });
// `--full-tree`: this script runs below the repository's root, the paths are the original's.
for (const entry of git("ls-tree", "-r", "-z", "--full-tree", commit, `${dir}/`).toString().split("\0").filter(Boolean)) {
	const [meta, path] = entry.split("\t") as [string, string];
	if (isTest(path)) continue;
	mkdirSync(dirname(join(upstreamDir, path)), { recursive: true });
	writeFileSync(join(upstreamDir, path), git("cat-file", "blob", meta.split(" ")[2]!));
}

const after = sources(upstreamDir);
pin.commits[dir] = commit;
pin.digest = digestOf(after);
writeFileSync(join(root, "lunar/pin.json"),`${JSON.stringify(pin, undefined, "\t")}\n`);

const blobIn = (files: typeof after, path: string) => (files.has(path) ? gitBlob(files.get(path)!) : undefined);
const stale = Object.keys(pin.replaces).filter((path) => blobIn(after, path) !== pin.replaces[path]);
const patched = new Map<string, string>();
const unpatched = inOrder(sources(join(root, "lunar/patches"))).filter(([file, patch]) => {
	const path = patchedPath(file);
	try {
		patched.set(path, applyPatch(file, patched.get(path) ?? after.get(path)!.toString("utf-8"), patch.toString("utf-8")));
		return false;
	} catch {
		return true;
	}
});
const arrived = [...after.keys()].filter((path) => !before.has(path) && existsSync(join(root, "lunar/files", path)));

console.log(`${dir}: ${previous?.slice(0, 7)} -> ${commit.slice(0, 7)}`);
for (const [title, paths] of [
	["Replaced by lunar/files, and changed or gone in the original", stale],
	["Only in lunar/files until now, and the original has one too", arrived],
	["Patches that no longer apply", unpatched.map(([file]) => file)],
] as const) {
	if (paths.length === 0) continue;
	console.log(`\n${title}:`);
	for (const path of paths) console.log(`  ${path}`);
}
if (stale.length > 0) console.log(`\nWhat changed: git diff ${previous?.slice(0, 7)} ${commit.slice(0, 7)} -- <file>`);
