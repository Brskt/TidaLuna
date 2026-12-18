import { type BuildOptions } from "esbuild";
import { readdirSync } from "fs";
import { resolve } from "path";

/** Early scripts built from TypeScript: `early-src/<name>.ts` becomes `early-runtime/<name>.js` in dist/. */
export const earlyScripts = (root: string): string[] =>
	readdirSync(resolve(root, "early-src"))
		.filter((name) => name.endsWith(".ts"))
		.map((name) => name.slice(0, -".ts".length));

/** Plain scripts like the hand-written ones of early-runtime/: one IIFE each, readable. */
export const earlyScriptOptions = (root: string): BuildOptions => ({
	entryPoints: earlyScripts(root).map((name) => resolve(root, "early-src", `${name}.ts`)),
	bundle: true,
	format: "iife",
	platform: "browser",
	target: "esnext",
	minify: false,
	legalComments: "none",
});
