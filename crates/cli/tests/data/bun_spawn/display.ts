// RUN: %tiers %s
// STDOUT-FILE: display.out
// ONLY: macos
// CWD: %t

import { stringWidth, stripANSI } from "bun";

const prompt = "\x1b[38;2;66;153;225m❯\x1b[0m \x1b]8;;file:///srv/app\x1b\\/srv/app\x1b]8;;\x1b\\ 👩🏽‍💻";
const fixtures = [prompt, "e\u0301/日本", "❤️‍🔥🇺🇸1️⃣", "👩\x1b[1m‍💻", "Ω·─\u0301", "\x9b31m红\x9b0m", "\x1bPignored\x07payload\x1b\\✓", "x\t\u00ady"];
// C1 introducers must still be parsed in a wide string with no ESC byte.
// ANSI between a base and a variation selector does not break the cluster.
for (const open of ["\x90", "\x98", "\x9d", "\x9e", "\x9f"]) {
	if (stringWidth(`❤${open}ignored\x9c\ufe0f`) !== stringWidth("❤️")) throw new Error("wide escape boundary");
}
// Literal options and the observable prototype/accessor path agree. Getters
// are read exactly once, in Bun's order.
if (stringWidth("Ω", { ambiguousIsNarrow: false }) !== 2 ||
    stringWidth("Ω", { ambiguousIsNarrow: "" }) !== 1 ||
    stringWidth("Ω", Object.create({ ambiguousIsNarrow: false })) !== 2) throw new Error("width options");
const mutable = { ambiguousIsNarrow: false };
for (let i = 0; i < 160; ++i) {
	mutable.ambiguousIsNarrow = (i & 1) !== 0;
	if (stringWidth("Ω", mutable) !== ((i & 1) ? 1 : 2)) throw new Error("stale width option");
}
const seen: string[] = [];
const changing = {
	get countAnsiEscapeCodes() { seen.push("count"); return false; },
	get ambiguousIsNarrow() { seen.push("narrow"); return false; },
	get perCodePoint() { seen.push("per"); return false; }
};
if (stringWidth("Ω", changing) !== 2 || seen.join(",") !== "count,narrow,per") throw new Error("width getters");

for (const text of fixtures) {
	console.log(JSON.stringify([stripANSI(text), stringWidth(text), stringWidth(text, { ambiguousIsNarrow: false }),
		stringWidth(text, { countAnsiEscapeCodes: true }), stringWidth(text, { perCodePoint: true })]));
}
for (let n = 0; n < 17; ++n) {
	const lead = "x".repeat(n);
	for (const tail of ["Ω 町", "©\ufe0f", "1\ufe0f\u20e3", "a\u0301", "क्\u200dष", "🧑\u200d🚀", "\x1b[0m字"]) {
		for (const opts of [{}, { ambiguousIsNarrow: false }, { perCodePoint: true }]) {
			if (stringWidth(lead + tail, opts) !== n + stringWidth(tail, opts)) throw new Error("ASCII-to-cluster width");
		}
	}
}
console.log(stringWidth(undefined), stringWidth(null), stringWidth(123), stripANSI(123), stringWidth === Bun.stringWidth, stripANSI === Bun.stripANSI);
