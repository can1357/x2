// RUN: %tiers %s
// STDOUT-FILE: semver.out
// ONLY: macos
// CWD: %t

// Bun 1.4.4, test/cli/install/semver.test.ts: ordering, coercion, partial bounds and u64 limits.
// ISC License, Copyright (c) Isaac Z. Schlueter and Contributors.
// Permission to use, copy, modify, and/or distribute this software for any purpose with or without
// fee is hereby granted, provided that the above copyright notice and this permission notice appear
// in all copies. THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES WITH
// REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF MERCHANTABILITY AND FITNESS. IN NO
// EVENT SHALL THE AUTHOR BE LIABLE FOR ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES
// OR ANY DAMAGES WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN ACTION OF
// CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR IN CONNECTION WITH THE USE
// OR PERFORMANCE OF THIS SOFTWARE.
import DefaultBun, { semver } from "bun";

console.log("identity", DefaultBun.semver === semver, Bun.semver === semver, Object.keys(semver).join(","));
console.log("methods", semver.order.name, semver.order.length, semver.satisfies.name, semver.satisfies.length);
const descriptor = Object.getOwnPropertyDescriptor(Bun, "semver")!;
console.log("descriptor", descriptor.writable, descriptor.configurable, descriptor.enumerable);

const max = "18446744073709551615";
for (const [a, b] of [
	[Bun.version, "1.4.4"], ["1.2.9", "1.2.10"], ["10.0.0", "2.9.9"],
	["1.2.3-rc.10", "1.2.3-rc.2"], ["1.2.3-2", "1.2.3-a"], ["1.2.3-a", "1.2.3-a.0"],
	["1.2.3-a", "1.2.3"], ["1.2.3+build-1", "1.2.3+other"], [" \tv1.2.3-rc.1+dev", "=1.2.3rc.1"],
	["1.2", "1.2.99"], ["1.9007199254740993.0", "1.9007199254740992.0"],
	[`1.0.${max}`, `1.${max}.0`], ["invalid", "\u00e9"],
]) console.log("order", Bun.semver.order(a, b));

for (const [v, r] of [
	["1.4.4", ">=1.4.4"], ["1.4.4", ">1.4.4"], ["1.2.3+local", "1.2.3+other"],
	["2.0.0", "^1.2 || ~2.0.0"], ["2.1.0", "^1.2 || ~2.0.0"], ["0.0.4", "^0.0.3"],
	["0.2.99", "^0.2.3"], ["0.3.0", "^0.2.3"], ["2.3.99", "1.2.3 - 2.3"], ["2.4.0", "1.2.3 - 2.3"],
	["1.7.0", "1.x >=1.5"], ["1.2.0", "1.x >=1.5"], ["2.0.0-rc.1", ">1 >=2.0.0-rc.0"],
	["2.1.0-rc.2", ">1 >=2.1.0-rc.0"], ["1.0.0-rc.1", "*"], ["1.0.0-01", "1.0.0-1"],
	["1.2", "*"], ["not-a-version", ""], ["1.0.0", "latest"], ["1.0.0", "\u00e9"],
	[`${max}.0.0`, `^${max}`], ["1.0.0", "1 || >18446744073709551616"],
]) console.log("satisfies", semver.satisfies(v, r));

for (const args of [[], ["nope"], ["1.2.3", "1.2.3x"], ["18446744073709551616", "0"], [Symbol("x"), "0"]]) {
	try { console.log("unexpected", semver.order(...args)); }
	catch (e) { console.log("error", e.name, JSON.stringify(e.message)); }
}
const calls: string[] = [];
const stringLike = (label: string) => ({ toString() { calls.push(label); return "1.2.3"; } });
console.log("coercion", semver.satisfies(stringLike("left"), stringLike("right")), calls.join(","));
