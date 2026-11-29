// RUN: %s
// STDOUT: ok

import assert from "node:assert/strict";
import { mkdtempSync, rmSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { pathToFileURL } from "node:url";
import { build } from "bun";

const outdir = mkdtempSync(join(tmpdir(), "x2-minify-"));
const source = `
export function externallyVisible(observableLocalValue) {
  const original = observableLocalValue;
  function shadow(observableLocalValue) { return { observableLocalValue }; }
  const probe = shadow(observableLocalValue + 1);
  const text = "true /  not  code";
  const answer = /true \\/  not  code/.test(text);
  return [original, probe.observableLocalValue, answer, text, true, false, 4 + +original];
}
export function getNames() {
  function descriptiveFunction() {}
  class DescriptiveClass {}
  const inferredArrow = () => 42;
  return [descriptiveFunction.name, DescriptiveClass.name, inferredArrow.name];
}
`;
try {
	const modes = [false, { whitespace: true }, { syntax: true }, { identifiers: true }, true,
		{ identifiers: true, whitespace: true, syntax: true, keepNames: true }];
	const emitted: string[] = [];
	for (let i = 0; i < modes.length; i++) {
		const entry = join(outdir, "input.js");
		const result = await build({ entrypoints: [entry], files: { [entry]: source }, outdir,
			naming: `bundle-${i}.mjs`, minify: modes[i] });
		assert(result.success);
		const artifact = result.outputs[0];
		emitted.push(await artifact.text());
		// This file and its name are produced by this iteration of the build.
		const linked = await import(pathToFileURL(artifact.path).href);
		assert.deepEqual(Object.keys(linked).sort(), ["externallyVisible", "getNames"]);
		assert.deepEqual(linked.externallyVisible(8), [8, 9, true, "true /  not  code", true, false, 12]);
		if (i === 5) {
			assert.equal(linked.externallyVisible.name, "externallyVisible");
			assert.deepEqual(linked.getNames(), ["descriptiveFunction", "DescriptiveClass", "inferredArrow"]);
		}
	}
	assert(emitted[1].length < emitted[0].length);
	assert(emitted[1].includes("descriptiveFunction"));
	assert(emitted[2].length < emitted[0].length);
	assert(emitted[2].includes("descriptiveFunction"));
	assert(!emitted[3].includes("descriptiveFunction"));
	assert(emitted[3].length < emitted[0].length);
	assert(emitted[4].length < emitted[1].length && emitted[4].length < emitted[3].length);
	const mapped = await build({ entrypoints: ["mapped.js"], minify: true, sourcemap: "external",
		files: { "mapped.js": 'export const first = "map first";\nexport const second = "map second";' } });
	const js = mapped.outputs.find((file) => file.kind === "entry-point")!;
	const map = await js.sourcemap!.json();
	const lines = (await js.text()).split("\n");
	// Decode the generated line numbers of the linker's two statement mappings.
	const mappedLines = map.mappings.split(";");
	for (const marker of ["map first", "map second"]) {
		const line = lines.findIndex((text) => text.includes(marker));
		assert(line >= 0 && mappedLines[line]);
	}
	console.log("ok");
} finally { rmSync(outdir, { recursive: true, force: true }); }
