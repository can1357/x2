// Loads omp's `@oh-my-pi/pi-natives` addon (napi-rs, oh-my-pi's packages/natives) the way
// its loader does (`process.dlopen`) and prints the results of a few of its functions as
// JSON, for comparing x2 with Bun:
//
//     export PI_NATIVES_DIR=<oh-my-pi>/packages/natives/native
//     bun napi/tools/pi_natives_probe.mjs > bun.json
//     target/release/x2 napi/tools/pi_natives_probe.mjs > x2.json && diff bun.json x2.json
//
// The calls cover synchronous functions taking and returning strings, numbers, arrays and
// objects (class-free napi-rs conversions), a Uint8Array argument, promise-returning async
// work, and `grep`'s thread-safe-function callback.

import { createRequire } from "node:module";
import path from "node:path";
import process from "node:process";

const natives = process.env.PI_NATIVES_DIR;
if (!natives) {
    console.error("set PI_NATIVES_DIR to oh-my-pi's packages/natives/native");
    process.exit(2);
}
const tag = `${process.platform}-${process.arch}`;
const addonModule = { exports: {} };
process.dlopen(addonModule, path.join(natives, `pi_natives.${tag}.node`));
const n = addonModule.exports;
const require = createRequire(import.meta.url);
const repo = path.dirname(path.dirname(path.dirname(require.resolve("./pi_natives_probe.mjs"))));

const out = {};
out.exports = Object.keys(n).length > 100;
out.buildVersion = typeof n.__piNativesBuildVersion();
out.visibleWidth = n.visibleWidth("h\u00e9llo \x1b[31mred\x1b[0m \u{1F600}\tx", 4);
out.truncateToWidth = n.truncateToWidth("hello wide world \u{1F600} more", 10, null, false, 4);
out.wrapTextWithAnsi = n.wrapTextWithAnsi("the \x1b[1mquick\x1b[22m brown fox jumps over", 10, 4);
out.sliceWithWidth = n.sliceWithWidth("abc\u{1F600}def", 2, 4, false, 4);
out.diffLineRuns = n.diffLineRuns("a\nb\nc\n", "a\nx\nc\nd\n");
out.search = n.search("foo\nbar foo\nbaz\n", { pattern: "foo" });
out.searchBytes = n.search(new TextEncoder().encode("one\ntwo\n"), { pattern: "t.o" });
out.htmlToMarkdown = await n.htmlToMarkdown("<h1>Title</h1><p>Some <b>bold</b> text</p>");
const streamed = [];
const grep = await n.grep(
  { pattern: "napi_get_cb_info", path: path.join(repo, "crates", "napi", "src"), glob: "*.rs" },
  (error, match) => streamed.push(error ? String(error) : match.path !== undefined),
);
out.grep = { matches: grep.totalMatches ?? grep.matches?.length, streamed: streamed.length > 0 };
console.log(JSON.stringify(out, null, 2));
