// RUN: %s
// STDOUT: ok

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, renameSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";

const root = mkdtempSync(join(tmpdir(), "x2-standalone-"));
try {
	const src = join(root, "inputs");
	mkdirSync(src);
	const entry = join(src, "entry.ts");
	writeFileSync(join(src, "data.bin"), new Uint8Array([0, 255, 17]));
	const config = join(src, "config");
	mkdirSync(config);
	writeFileSync(join(config, "app.txt"), "relocated");
	writeFileSync(join(src, "helper.ts"), "export const code: number = 23");
	writeFileSync(entry, `
		import { code } from "./helper";
		import asset from "./data.bin" with { type: "file" };
		import { readFileSync, readdirSync } from "node:fs";
		console.log(JSON.stringify([process.argv, process.execArgv, import.meta.path, Bun.main, import.meta.main,
			Bun.embeddedFiles.map(file => file.name), Array.from(await Bun.file(asset).slice(1).bytes()), Array.from(readFileSync(asset)),
			Bun.isStandaloneExecutable, readFileSync(import.meta.dir + "/config/app.txt", "utf8"), readdirSync(import.meta.dir + "/config")]));
		process.exit(code);
	`);
	const built = await Bun.build({ entrypoints: [entry], compile: { outfile: join(src, "program"), execArgv: ["--standalone-app-flag"], assets: [config] } });
	assert.equal(built.outputs.length, 1);
	const artifact = built.outputs[0];
	assert.equal(artifact.kind, "entry-point");
	assert.match(await artifact.text(), /standalone|JSON\.stringify/);
	const moved = join(root, "moved-program");
	renameSync(artifact.path, moved);
	rmSync(src, { recursive: true });
	const run = Bun.spawnSync([moved, "--dump=bc", "two words"], {
		cwd: root, env: { PATH: "", X2_STDLIB: join(root, "nonexistent") }, timeout: 15000,
	});
	assert.equal(run.exitCode, 23, run.stderr.toString());
	const [argv, execArgv, meta, main, isMain, names, sliced, bytes, standalone, text, entries] = JSON.parse(run.stdout.toString());
	assert.deepEqual(argv, ["bun", "/$bunfs/root/program", "--dump=bc", "two words"]);
	assert.deepEqual(execArgv, ["--standalone-app-flag"]);
	assert.equal(meta, argv[1]); assert.equal(main, meta); assert.equal(isMain, true);
	assert.equal(names[0], "config/app.txt"); assert.match(names[1], /^data-.*\.bin$/);
	assert.equal(standalone, true); assert.equal(text, "relocated"); assert.deepEqual(entries, ["app.txt"]);
	assert.deepEqual(sliced, [255, 17]); assert.deepEqual(bytes, [0, 255, 17]);
	assert.throws(() => Bun.build({ entrypoints: [entry], compile: "bun-unsupported-host" }));
} finally { rmSync(root, { recursive: true, force: true }); }
console.log("ok");
