// RUN: %s
// STDOUT: ok.out
// ONLY: macos linux

import assert from "node:assert/strict";
import { mkdirSync, mkdtempSync, readFileSync, rmSync, symlinkSync } from "node:fs";
import { tmpdir } from "node:os";
import { join } from "node:path";
import { Archive, markdown } from "bun";

const bytes = new Uint8Array([0, 255, 17]);
const archive = new Archive({ "src/main.ts": "export {}", "src/main.test.ts": "test", "bin/raw": bytes }, { compress: "gzip", level: 12 });
bytes[1] = 0;
const snapshot = new Archive(await archive.bytes());
const files = await snapshot.files(["src/**", "bin/**", "!**/*.test.ts"]);
assert.deepEqual([...files.keys()], ["src/main.ts", "bin/raw"]);
assert.deepEqual([...new Uint8Array(await files.get("bin/raw")!.arrayBuffer())], [0, 255, 17]);

const tmp = mkdtempSync(join(tmpdir(), "x2-archive-"));
try {
	const root = join(tmp, "root");
	const outside = join(tmp, "outside");
	mkdirSync(root);
	mkdirSync(outside);
	symlinkSync(outside, join(root, "src"));
	// A glob skips entries that would have written through the out-of-root symlink.
	assert.equal(await snapshot.extract(root, { glob: ["src/**", "bin/**"] }), 1);
	assert.deepEqual([...readFileSync(join(root, "bin", "raw"))], [0, 255, 17]);
	assert.throws(() => readFileSync(join(outside, "main.ts")), { code: "ENOENT" });
} finally {
	rmSync(tmp, { recursive: true, force: true });
}

const source = "## Hello **World**\n\n[doc][ref] and &amp;\n\n[ref]: <a path> \"A &amp; B\"";
assert.equal(markdown.html(source, { headings: true }), '<h2 id="hello-world"><a href="#hello-world">Hello <strong>World</strong></a></h2>\n<p><a href="a%20path" title="A &amp; B">doc</a> and &amp;</p>\n');
assert.equal(markdown.render(source, {
	heading: (text, { id }) => `${id}:${text}\n`,
	link: (text, { href, title }) => `${text}(${href}, ${title})`,
}, { headings: { ids: true } }), "hello-world:Hello World\ndoc(a path, A &amp; B) and &");

const strong = () => null;
const actual = markdown.react("## **Text**  \n\nhello  \nworld", { strong }, { reactVersion: 18 });
assert.deepEqual(actual, {
	$$typeof: Symbol.for("react.element"),
	type: Symbol.for("react.fragment"),
	key: null, ref: null,
	props: { children: [
		{ $$typeof: Symbol.for("react.element"), type: "h2", key: null, ref: null, props: { children: [
			{ $$typeof: Symbol.for("react.element"), type: strong, key: null, ref: null, props: { children: ["Text"] } },
		] } },
		{ $$typeof: Symbol.for("react.element"), type: "p", key: null, ref: null, props: { children: [
			"hello", { $$typeof: Symbol.for("react.element"), type: "br", key: null, ref: null, props: {} }, "world",
		] } },
	] },
});

const encoded = new TextEncoder().encode("# pinned");
const view = new Uint8Array(new ArrayBuffer(encoded.length, { maxByteLength: encoded.length }));
view.set(encoded);
assert.equal(markdown.html(view, { get autolinks() { view.buffer.resize(0); return true; } }), "<h1>pinned</h1>\n");
assert.equal(view.byteLength, 0);

const expectedThrow = new Error("render aborted");
assert.throws(() => markdown.render(encoded, {
	heading() {
		assert.deepEqual([...new Uint8Array(encoded.buffer.transfer())], [...encoded]);
		assert.equal(encoded.buffer.detached, false);
		throw expectedThrow;
	},
}), error => error === expectedThrow);
encoded.buffer.transfer();
assert.equal(encoded.buffer.detached, true);
console.log("ok");
