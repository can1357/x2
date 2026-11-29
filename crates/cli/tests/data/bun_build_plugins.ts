// RUN: %s
// STDOUT: ok

import assert from "node:assert/strict";
import { mkdtempSync, realpathSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { build } from "bun";

const dir = mkdtempSync(join(tmpdir(), "x2-build-plugins-"));
const entry = join(dir, "entry.ts");
try {
	writeFileSync(entry, 'import { word } from "virtual:data"; import "virtual:signal"; export default word;');
	async function run(word: string) {
		const events: string[] = [];
		let signaled = false;
		const config = {
			entrypoints: [entry], outdir: join(dir, word), naming: "result.mjs", target: "node" as const,
			plugins: [{
				name: "virtual-fixture",
				async setup(b: Bun.PluginBuilder) {
					assert.equal(b.config, config);
					b.onStart(async () => {
						events.push("start");
						await Promise.resolve();
						events.push("ready");
					});
					await Promise.resolve();
					b.onResolve({ filter: /^virtual:/g }, () => undefined)
						.onResolve({ filter: /^virtual:/g }, async args => {
							assert(events.includes("ready"));
							assert.equal(args.importer, realpathSync(entry));
							assert.equal(args.namespace, "file");
							assert.equal(args.kind, "import-statement");
							assert.equal(args.resolveDir, realpathSync(dir));
							return { path: args.path.slice(8), namespace: "memory" };
						});
					b.onLoad({ namespace: "memory", filter: /^signal$/ }, () => {
						signaled = true;
						return { contents: "", loader: "js" };
					});
					b.onLoad({ namespace: "memory", filter: /^data$/ }, async ({ namespace, loader, defer }) => {
						assert.equal(namespace, "memory");
						assert.equal(loader, "js");
						await defer();
						assert(signaled, "defer must let other modules load first");
						return { loader: "object", exports: { word } };
					});
					b.onEnd(async result => {
						assert(result.success);
						assert.equal(result.outputs.length, 1);
						await Promise.resolve();
						events.push("end");
					});
				},
			}],
		};
		const result = await build(config);
		assert.deepEqual(events, ["start", "ready", "end"]);
		// Each build creates its module in a new temporary directory.
		return (await import(pathToFileURL(result.outputs[0].path).href)).default;
	}
	assert.deepEqual(await Promise.all([run("first"), run("second")]), ["first", "second"]);

	const failed = await build({ entrypoints: [entry], throw: false });
	assert.equal(failed.success, false); // The preceding builds did not register runtime or process-wide hooks.
	let ended = false;
	const broken = await build({ entrypoints: [entry], throw: false, plugins: [{ name: "broken", setup(b) {
		b.onLoad({ filter: /entry\.ts$/ }, async () => { throw new Error("could not load plugin source"); });
		b.onEnd(result => { assert.equal(result.success, false); ended = true; });
	} }] });
	assert(ended);
	assert.equal(broken.success, false);
	assert(broken.logs.some(log => log.message.includes("could not load plugin source")));

	const endError = new Error("onEnd failed");
	let lastEnd = false;
	await assert.rejects(build({ entrypoints: [entry], throw: false, plugins: [{ name: "end-error", setup(b) {
		b.onEnd(() => { throw endError; }).onEnd(() => { lastEnd = true; });
	} }] }), error => error === endError);
	assert(lastEnd);
	assert.throws(() => build({ entrypoints: [entry], plugins: [{ name: "", setup() {} }] }), /non-empty name/);
	console.log("ok");
} finally { rmSync(dir, { recursive: true, force: true }); }
