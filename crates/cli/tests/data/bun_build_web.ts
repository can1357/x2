// RUN: %s
// STDOUT: ok

import assert from "node:assert/strict";
import { mkdtempSync, mkdirSync, readFileSync, rmSync, writeFileSync } from "node:fs";
import { tmpdir } from "node:os";
import { dirname, join, resolve } from "node:path";
import { pathToFileURL } from "node:url";
import { build } from "bun";

const root = mkdtempSync(join(tmpdir(), "x2-web-build-"));
try {
	function file(name: string, text: string | Uint8Array) {
		const path = join(root, name);
		mkdirSync(dirname(path), { recursive: true });
		writeFileSync(path, text);
		return path;
	}
	const page = file("index.html", `<html><head><link rel=stylesheet href=./styles/main.css></head><body>
<!-- <img src=missing.png> --> <img src="./icons/a.png">
<script>const markup = '<img src="also-missing.png">';</script>
<script src="./js/app.ts"></script><script src="https://example.invalid/ext.js"></script></body></html>`);
	file("icons/a.png", "web");
	file("styles/main.css", '@import "./nested/theme.css" print; .picture { background: url(../icons/a.png) }');
	file("styles/nested/theme.css", 'h1 { opacity: .8 }');
	file("styles/base.module.css", '.base { margin: 1px }');
	file("styles/side.module.css", '.card { composes: base from "./base.module.css"; padding: 4px }');
	const wasm = file("js/empty.wasm", Uint8Array.of(0, 97, 115, 109, 1, 0, 0, 0));
	file("js/helper.ts", 'export const value: number = 7');
	file("js/app.ts", `import style from "../styles/side.module.css";
import binary from "./empty.wasm"; import {value} from "./helper.ts";
globalThis.__bundledPage = [style.card, binary, value]`);
	const outdir = join(root, "out");
	const result = await build({ entrypoints: [page], root, outdir, minify: true });
	const html = result.outputs.find(f => f.type.startsWith("text/html"))!;
	assert.equal(html.kind, "entry-point");
	assert.equal(html.loader, "html");
	const output = await html.text();
	assert.ok(output.includes('const markup = \'<img src="also-missing.png">\';'));
	assert.ok(output.includes('src="https://example.invalid/ext.js"'));
	const cssPath = resolve(dirname(html.path), /<link rel="stylesheet"[^>]* href="([^"]+)"/.exec(output)![1]);
	const css = result.outputs.find(f => f.path === cssPath)!;
	assert.equal(css.kind, "asset");
	const style = await css.text();
	assert.match(style, /@media print\s*\{h1\{/);
	assert.ok(style.includes("data:image/png;base64,d2Vi"));
	const img = /<img src="([^"]+)"/.exec(output)![1];
	assert.equal(readFileSync(resolve(dirname(html.path), img), "utf8"), "web");
	assert.match(img, /a-5vb00430\.png$/);
	const script = /<script type="module"[^>]* src="([^"]+)"/.exec(output)![1];
	const jsPath = resolve(dirname(html.path), script);
	// Both modules below are generated in the temporary directory by this build.
	await import(pathToFileURL(jsPath).href);
	const [names, binary, value]: [string, string, number] = Reflect.get(globalThis, "__bundledPage");
	assert.equal(value, 7);
	const classes = names.split(" ");
	assert.equal(classes.length, 2);
	for (const name of classes) assert.ok(style.includes("." + name));
	assert.deepEqual(readFileSync(resolve(dirname(jsPath), binary)), readFileSync(wasm));

	// A Wasm entry has both a binary asset and a JS default-export wrapper.
	const wasmBuild = await build({ entrypoints: [wasm], outdir: join(root, "wasm-out") });
	const wrapper = wasmBuild.outputs.find(f => f.kind === "entry-point")!;
	assert.equal(wrapper.loader, "wasm");
	const binaryAsset = wasmBuild.outputs.find(f => f.kind === "asset")!;
	assert.equal(binaryAsset.type, "application/wasm");
	assert.equal(resolve(dirname(wrapper.path), (await import(pathToFileURL(wrapper.path).href)).default), binaryAsset.path);

	const server = file("server.ts", 'import page from "./index.html"; export default page');
	const serverOut = join(root, "server-out");
	const ssr = await build({ entrypoints: [server], target: "bun", root, outdir: serverOut });
	const js = ssr.outputs.find(f => f.path.endsWith("/server.js"))!;
	const manifest = (await import(pathToFileURL(js.path).href)).default;
	assert.match(manifest.index, /index\.html$/);
	for (const item of manifest.files) {
		assert.ok(readFileSync(resolve(serverOut, item.path)).length);
		assert.ok(item.headers.etag && item.headers['content-type']);
	}
	assert.ok(manifest.files.some(f => f.path === manifest.index && f.loader === "html" && f.isEntry));
	assert.ok(manifest.files.some(f => f.loader === "wasm" && !f.isEntry));
	assert.equal(manifest.files.find(f => f.input.endsWith("a.png")).headers.etag, "xXvrwICkQ6A");
	console.log("ok");
} finally { rmSync(root, { recursive: true, force: true }); }
