// RUN: %s
// STDOUT: ok.out

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { build } from "bun";

const outdir = mkdtempSync(join(tmpdir(), "x2-bun-build-"));
try {
	const app = join(outdir, "app");
	const pkg = join(outdir, "node_modules", "fixture-bun-build");
	mkdirSync(pkg, { recursive: true });
	writeFileSync(join(pkg, "package.json"), '{"exports":{"custom":"./chosen.js","default":"./other.js"}}');
	writeFileSync(join(pkg, "chosen.js"), 'export default "custom"');
	writeFileSync(join(pkg, "other.js"), 'export default "fallback"');
	const project = {
		[join(app, "entry.ts")]: `
			import { count, increment } from "./counter.ts";
			import { latest } from "./relay.ts";
			import { join } from "node:path";
			import config from "./data.json";
			import asset from "./asset.txt";
			import condition from "fixture-bun-build";
			export function execute() {
				increment();
				return [count, latest(), join("left", "right"), config.value, asset, condition];
			}
		`,
		[join(app, "counter.ts")]: `
			import { start } from "./relay.ts";
			export let count: number = start();
			export function increment() { count++; }
		`,
		[join(app, "relay.ts")]: `
			import { count } from "./counter.ts";
			export function start() { return 3; }
			export function latest() { return count; }
		`,
		[join(app, "data.json")]: '{"value":true}',
		[join(app, "asset.txt")]: "bundled asset",
	};
	const result = await build({
		entrypoints: [join(app, "entry.ts")], files: project, target: "node", outdir, conditions: ["custom"],
		naming: { entry: "bundle.mjs", asset: "data/[name].[ext]" }, loader: { ".txt": "file" }, sourcemap: "linked", metafile: true,
	});
	assert(result.success);
	const entry = result.outputs.find((file) => file.kind === "entry-point")!;
	const map = result.outputs.find((file) => file.kind === "sourcemap")!;
	const asset = result.outputs.find((file) => file.kind === "asset")!;
	assert.equal(entry.kind, "entry-point");
	assert.equal(entry.type, "text/javascript;charset=utf-8");
	assert.equal(entry.sourcemap, map);
	assert.equal(map.kind, "sourcemap");
	assert.equal(asset.kind, "asset");
	assert.equal(new Response(entry).headers.get("content-type"), entry.type);
	assert.equal(readFileSync(entry.path, "utf8"), await entry.text());
	assert.equal(readFileSync(asset.path, "utf8"), "bundled asset");
	assert.equal((await map.json()).version, 3);
	assert(result.metafile && Object.keys(result.metafile.inputs).some((path) => path.endsWith("/app/relay.ts")));
	// The module does not exist until the build has written it to the temporary directory.
	const linked = await import(pathToFileURL(entry.path).href);
	assert.deepEqual(linked.execute(), [4, 4, join("left", "right"), true, "./data/asset.txt", "custom"]);
	assert.deepEqual(linked.execute(), [5, 5, join("left", "right"), true, "./data/asset.txt", "custom"]);

	const missing = { entrypoints: ["missing.ts"] };
	await assert.rejects(build(missing), (error) => error instanceof AggregateError &&
		error.errors[0] instanceof BuildMessage && error.errors[0].position === null);
	const failed = await build({ entrypoints: ["broken.ts"], files: { "broken.ts": 'import "./missing.ts";' }, throw: false });
	assert.equal(failed.success, false);
	assert.deepEqual(failed.outputs, []);
	assert(failed.logs[0] instanceof ResolveMessage);
	assert.equal(failed.logs[0].position?.line, 1);
	assert.throws(() => build({ entrypoints: [] }), TypeError);
	console.log("ok");
} finally { rmSync(outdir, { recursive: true, force: true }); }
