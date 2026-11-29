// RUN: %tiers %s
// STDOUT-FILE: utilities.out
// ONLY: macos
// CWD: %t

import { escapeHTML, fileURLToPath, nanoseconds, pathToFileURL, wrapAnsi } from "bun";
import { jest } from "bun:test";
import assert from "node:assert/strict";

const quoted = { toString: () => "<😀&'\">\0" };
assert.equal(escapeHTML(quoted), "&lt;😀&amp;&#x27;&quot;&gt;\0");
assert.throws(() => Reflect.apply(escapeHTML, null, [Symbol()]), TypeError);

assert.equal(pathToFileURL("//tmp/a//../x?#\\ø//").href, "file:////tmp/a/x%3F%23%5C%C3%B8//");
assert.equal(pathToFileURL({ toString: () => "a//b///" }).href, `${pathToFileURL(".").href}/a/b/`);
assert.equal(fileURLToPath("file://localhost/a%40%4G%00%EF%BB%BF?not-part#of-path"), "/a@%4G\0\uFEFF");
assert.equal(fileURLToPath(new URL("file:///a%FFb")), "");
assert.throws(() => fileURLToPath("file:///a%2fB"), { code: "ERR_INVALID_FILE_URL_PATH" });
assert.throws(() => fileURLToPath("not a URL"), { code: "ERR_INVALID_URL_SCHEME" });
assert.throws(() => fileURLToPath(new Proxy(new URL("file:///a"), {})), { code: "ERR_INVALID_ARG_TYPE" });

const startLink = "\x1b]8;id=t;https://ex/a b\x1b\\";
const closeLink = "\x1b]8;;\x07";
assert.equal(
	wrapAnsi(`${startLink}\x9b31mlong word${closeLink}\x1b[0m`, 4),
	`${startLink}\x9b31mlong${closeLink}\x1b[39m\n\x1b[31m\x1b]8;id=t;https://ex/a b\x07word${closeLink}\x1b[0m`,
);
assert.equal(wrapAnsi("aa \u20e3bb cc", 8, { wordWrap: false }), "aa \u20e3bb c\nc");
assert.equal(wrapAnsi("hello world", 5, { trim: false }), "hello\n \nworld");
assert.equal(wrapAnsi(" ab \u200b cd\ref\r\n", 2, { hard: true }), "ab\u200b\ncd\nef\n");
assert.equal(wrapAnsi("", Infinity, { get trim() { throw new Error("unused options"); } }), "");

assert(Number.isInteger(nanoseconds()));
jest.useFakeTimers();
try {
	assert.equal(nanoseconds(), 0);
	jest.advanceTimersByTime(17);
	assert.equal(nanoseconds(), 17_000_000);
	jest.setSystemTime(4);
	assert.equal(nanoseconds(), 17_000_000);
} finally {
	jest.useRealTimers();
}
console.log("ok");
