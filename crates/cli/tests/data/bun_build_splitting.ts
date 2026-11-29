// RUN: %s
// STDOUT: ok

import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { build } from "bun";

const dir = mkdtempSync(join(tmpdir(), "x2-split-"));
try {
	const files = {
		"a.ts": 'import { next } from "./shared.ts"; export { next }; export const load = () => import("./lazy.ts");',
		"b.ts": 'export { next } from "./shared.ts";',
		"shared.ts": 'let count = 0; export function next() { return ++count }',
		"lazy.ts": 'import { next } from "./shared.ts"; globalThis.lazyRan = next(); export const value = globalThis.lazyRan;',
	};
	const result = await build({ entrypoints: ["a.ts", "b.ts"], files, outdir: dir, splitting: true,
		naming: { entry: "entry/[name].mjs", chunk: "chunks/[name]-[hash].mjs" }, metafile: true });
	assert.equal(result.outputs.filter(o => o.kind === "chunk").length, 2);
	// These files, their lazy imports, and their shared state exist only after linking.
	const a = await import(pathToFileURL(join(dir, "entry/a.mjs")).href);
	const b = await import(pathToFileURL(join(dir, "entry/b.mjs")).href);
	assert.equal(a.next, b.next);
	assert.deepEqual([a.next(), b.next(), globalThis.lazyRan], [1, 2, undefined]);
	const lazy = await a.load();
	assert.equal(lazy.value, 3);
	assert.equal(await a.load(), lazy);
	const links = Object.values(result.metafile!.outputs).flatMap(o => o.imports);
	assert(links.some(l => l.kind === "dynamic-import" && !l.external));
	assert(links.some(l => l.kind === "import-statement" && !l.external));

	const single = await build({ entrypoints: ["app.js"], outdir: dir, naming: "single.mjs", files: {
		"app.js": 'export const read = () => require("./value.cjs"); export const load = () => import("./value.cjs"); export const later = () => import("./async.js");',
		"async.js": 'import { value } from "./await.js"; export const double = value * 2;',
		"await.js": 'export const value = await Promise.resolve(6);',
		"value.cjs": 'globalThis.lazyRan += 1; module.exports = { x: globalThis.lazyRan }',
	} });
	assert.equal(single.outputs.length, 1);
	const app = await import(pathToFileURL(single.outputs[0].path).href);
	assert.equal(globalThis.lazyRan, 3);
	assert.equal(app.read().x, 4);
	assert.equal((await app.load()).default, app.read());
	assert.equal(globalThis.lazyRan, 4);
	const [first, second] = await Promise.all([app.later(), app.later()]);
	assert.equal(first, second);
	assert.equal(first.double, 12);
	const shared = {
		"one.js": 'import {x} from "./x.js"; import {y} from "./y.js"; export const sum = x + y;',
		"two.js": 'export {x} from "./x.js"; export {y} from "./y.js";',
		"x.js": 'export const x = 2;',
		"y.js": 'export const y = 3;',
	};
	const folded = await build({ entrypoints: ["one.js", "two.js"], files: shared, outdir: dir, naming: { entry: "[name].mjs", chunk: "[hash].mjs" },
		splitting: true, minChunkSize: 1000 });
	assert.equal(folded.outputs.filter(f => f.kind === "chunk").length, 1);
	assert.equal((await import(pathToFileURL(join(dir, "one.mjs")).href)).sum, 5);

	const required = await build({ entrypoints: ["main.js"], target: "bun", splitting: true, outdir: dir,
		naming: { entry: "required.mjs", chunk: "req-[hash].mjs" }, files: {
			"main.js": 'export const f = () => require("./child.js").answer;',
			"child.js": 'globalThis.requiredRan = 42; export const answer = globalThis.requiredRan;',
		} });
	assert(required.outputs.some(f => f.kind === "chunk"));
	const parent = await import(pathToFileURL(join(dir, "required.mjs")).href);
	assert.equal(globalThis.requiredRan, undefined);
	assert.equal(parent.f(), 42);
	const failed = await build({ entrypoints: ["a.ts"], files, splitting: true, format: "cjs", throw: false });
	assert(!failed.success && !failed.outputs.length);
	console.log("ok");
} finally { rmSync(dir, { recursive: true, force: true }); }
