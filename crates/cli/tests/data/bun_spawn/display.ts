import { stringWidth, stripANSI } from "bun";

const prompt = "\x1b[38;2;66;153;225m❯\x1b[0m \x1b]8;;file:///work/pi\x1b\\/work/pi\x1b]8;;\x1b\\ 👩🏽‍💻";
const fixtures = [prompt, "e\u0301/日本", "❤️‍🔥🇺🇸1️⃣", "👩\x1b[1m‍💻", "Ω·─\u0301", "\x9b31m红\x9b0m", "\x1bPignored\x07payload\x1b\\✓", "x\t\u00ady"];
// C1 introducers must still be parsed in a wide string with no ESC byte.
// ANSI between a base and a variation selector does not break the cluster.
for (const open of ["\x90", "\x98", "\x9d", "\x9e", "\x9f"]) {
	if (stringWidth(`❤${open}ignored\x9c\ufe0f`) !== stringWidth("❤️")) throw new Error("wide escape boundary");
}
for (const text of fixtures) {
	console.log(JSON.stringify([stripANSI(text), stringWidth(text), stringWidth(text, { ambiguousIsNarrow: false }),
		stringWidth(text, { countAnsiEscapeCodes: true }), stringWidth(text, { perCodePoint: true })]));
}
console.log(stringWidth(undefined), stringWidth(null), stringWidth(123), stripANSI(123), stringWidth === Bun.stringWidth, stripANSI === Bun.stripANSI);
