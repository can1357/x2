// Oracle: node regexp-wide-scans.test.ts and x2 regexp-wide-scans.test.ts print the same stdout.
// Global and sticky scans resumed at `lastIndex` over subjects with astral characters (and
// two-byte and one-byte ones), where most units start no match: markup classes, a folded
// URL alternation, word boundaries, the Kelvin sign under `/k/iu`, astral patterns with and
// without `u`, negated classes, and long documents whose matches lie far apart.

const base = [
	"Prose with **bold**, _italic_, `code`, a [link](https://example.com/docs) and \u{1F680} emoji,\nlong enough to wrap.",
	"> quote \u{1F600}\n> > nested \u8a9e\n- item www.example.org and ftp://host",
	"\u{212A}elvin kay \u{1F600} K", "\u8a9e\u8a9e plain \\[ math $$", "a\u{1F600}b word wordy sword", "", "\u{1F600}",
	"plain ascii words only, nothing special at all",
];
const docs = [...base, base.join("\n\n"), (base.join("\n\n") + "x".repeat(300)).repeat(4)];
const patterns: [string, RegExp][] = [
	["token", /[\\`<[!*_~\n]/g], ["special", /[\\`<[\]]/g], ["url", /https?:\/\/|ftp:\/\/|www\./gi],
	["word", /\bword\b/g], ["kay", /k/giu], ["kayplain", /k/gi], ["astral", /\u{1F600}/gu], ["astral16", /\ud83d/g],
	["notab", /[^a]b/g], ["math", /\$\$|\\\[/g], ["sticky", /[a-z]+/y],
];

let digest = 0;
const seen = new Map<string, string>();
function note(key: string, value: string): void {
	if (!seen.has(key)) seen.set(key, value);
	else if (seen.get(key) !== value) seen.set(key, `${seen.get(key)} != ${value}`);
	for (let i = 0; i < value.length; i++) digest = (digest * 31 + value.charCodeAt(i)) >>> 0;
}

for (let round = 0; round < 60; round++) {
	for (let d = 0; d < docs.length; d++) {
		const doc = docs[d]!;
		for (const [name, re] of patterns) {
			re.lastIndex = round % 5;
			const hits: number[] = [];
			let m: RegExpExecArray | null;
			while ((m = re.exec(doc)) !== null && hits.length < 400) {
				hits.push(m.index, m[0].length);
				if (m[0].length === 0) re.lastIndex++;
				if (re.sticky) re.lastIndex++;
			}
			note(`${name} exec ${d} ${round % 5}`, hits.join(","));
			re.lastIndex = round % 7;
			let tests = 0;
			while (re.test(doc) && tests < 400) tests++;
			note(`${name} test ${d} ${round % 7}`, `${tests} ${re.lastIndex}`);
		}
	}
}
for (const [key, value] of seen) console.log(`${key}: ${value}`);
console.log(`digest ${digest}`);
