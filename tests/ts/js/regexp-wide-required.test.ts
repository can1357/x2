// Oracle: node regexp-wide-required.test.ts and x2 regexp-wide-required.test.ts print the same stdout.
// Searches over two-byte and astral subjects that hold none (or some) of the characters every
// match needs: line-ending and tab normalization of a document with emoji, scans resumed at
// `lastIndex` (reset by a miss), `search`, `split` and `matchAll`, folded patterns whose
// matches include wider characters (the Kelvin sign, long s), and lone surrogates.

const base = [
	"Prose with **bold**, a [link](https://example.com) and \u{1F680} emoji,\nlong enough to wrap.",
	"> quote \u{1F600}\n> > nested \u8a9e\n",
	"tab\there \u{1F600}", "crlf\r\nline \u{1F680}\rend", "\u8a9e\u8a9e plain", "\u{212A}elvin \u{1F600}", "\u017Fun \u{1F600}",
	"lone \ud83d here", "price \u20AC5 \u{1F600}", "caf\u00e9 \u{1F600} 12px", "", "\u{1F600}",
];
const docs = [...base, base.join("\n\n"), base.join("\n\n").repeat(8)];

const patterns: [string, RegExp][] = [
	["crlf", /\r\n|\r/g], ["tab", /\t/g], ["kay", /k/iu], ["kayg", /k/gi], ["longs", /s/iu], ["px", /\d+px/g],
	["euro", /\u20AC\d/], ["math", /(?:^|\n)[ \t>]*(?:\$\$|\\\[)/], ["fence", /\n[ \t]*(?:`{3,}|~{3,})[ \t]*\n?$/],
	["hash", /[ \t]+#/], ["surrogate", /\ud83d/], ["url", /https?:\/\/|ftp:\/\/|www\./gi],
];

const out: string[] = [];
let digest = 0;
const seen = new Map<string, string>();
function note(key: string, value: string): void {
	if (!seen.has(key)) seen.set(key, value);
	else if (seen.get(key) !== value) seen.set(key, `${seen.get(key)} != ${value}`);
	for (let i = 0; i < value.length; i++) digest = (digest * 31 + value.charCodeAt(i)) >>> 0;
}

for (let round = 0; round < 200; round++) {
	for (let d = 0; d < docs.length; d++) {
		const doc = docs[d]!;
		note(`normalize ${d}`, doc.replace(/\r\n|\r/g, "\n").replace(/\t/g, "    ").length.toString());
		for (const [name, re] of patterns) {
			re.lastIndex = round % 7;
			const tested = re.test(doc);
			note(`${name} test ${d} ${round % 7}`, `${tested} ${re.lastIndex}`);
			re.lastIndex = 0;
			note(`${name} search ${d}`, String(doc.search(re)));
			if (re.global) {
				note(`${name} all ${d}`, Array.from(doc.matchAll(re), (m) => `${m.index}:${JSON.stringify(m[0])}`).join(","));
				note(`${name} replace ${d}`, JSON.stringify(doc.replace(re, "<$&>").slice(0, 120)));
			} else {
				const m = re.exec(doc);
				note(`${name} exec ${d}`, m === null ? "null" : `${m.index}:${JSON.stringify(m[0])}`);
			}
			note(`${name} split ${d}`, String(doc.split(re).length));
		}
	}
}
for (const [key, value] of seen) out.push(`${key}: ${value}`);
console.log(out.join("\n"));
console.log(`digest ${digest}`);
