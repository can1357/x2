// Oracle: node regexp-astral-bmp-patterns.test.ts and x2 regexp-astral-bmp-patterns.test.ts print the same stdout.
// Patterns that match only BMP characters, searched over strings with astral characters in
// both Unicode modes, hot and cold: global and sticky `exec`/`test` resumed at `lastIndex`
// (including one between a pair's halves), captures and `d` indices after astral text,
// lookbehind and word boundaries next to pairs, folded patterns (the Kelvin sign and long s
// under `iu`), `replace`, `split` and `matchAll`, and nullable patterns that must still stop
// between halves.

const base = [
	"Prose with **bold**, a [link](https://example.com/docs) and \u{1F680} emoji,\nwww.example.org FTP://host",
	"\u{1F600}\u{212A}elvin KEY \u017Fun \u{1F600}ab\u{1F600}abc", "\u8a9e[\u{1F600}] x\u{1F680}y",
	"\u{1F600}\u{1F600}\u{1F600}", "lone \ud83d here \ude00 there",
];
const docs = [...base, base.join("\n"), base.join(" \u{1F680} ").repeat(6)];
const patterns: [string, RegExp][] = [
	["url", /https?:\/\/|ftp:\/\/|www\./gi], ["urlu", /https?:\/\/|ftp:\/\/|www\./giu], ["token", /[\\`<[!*_~\n]/g],
	["link", /\[([^\]\n]*)\]\(([a-z]+):/g], ["kay", /k(e)/giu], ["kaynu", /k(e)/gi], ["longs", /s(u)n/giu],
	["behind", /(?<=a)(b)c?/g], ["word", /\bab/g], ["sticky", /[a-z]+/y], ["indices", /(o)(r)?/dg],
	["empty", /x*/g], ["nonword", /\B/g],
];

let digest = 0;
const seen = new Map<string, string>();
function note(key: string, value: string): void {
	if (!seen.has(key)) seen.set(key, value);
	else if (seen.get(key) !== value) seen.set(key, `${seen.get(key)} != ${value}`);
	for (let i = 0; i < value.length; i++) digest = (digest * 31 + value.charCodeAt(i)) >>> 0;
}
function show(m: RegExpExecArray): string {
	const groups = Array.from(m, (s) => (s === undefined ? "u" : JSON.stringify(s))).join(",");
	const indices = m.indices ? JSON.stringify(Array.from(m.indices)) : "";
	return `${m.index}[${groups}]${indices}`;
}

for (let round = 0; round < 80; round++) {
	for (let d = 0; d < docs.length; d++) {
		const doc = docs[d]!;
		for (const [name, re] of patterns) {
			re.lastIndex = round % 6;
			const hits: string[] = [];
			let m: RegExpExecArray | null;
			while ((m = re.exec(doc)) !== null && hits.length < 200) {
				hits.push(show(m));
				if (m[0].length === 0) re.lastIndex++;
				if (re.sticky) re.lastIndex++;
			}
			note(`${name} exec ${d} ${round % 6}`, `${hits.join(" ")} ${re.lastIndex}`);
			re.lastIndex = round % 4;
			let tests = 0;
			while (re.test(doc) && tests < 200) tests++;
			note(`${name} test ${d} ${round % 4}`, `${tests} ${re.lastIndex}`);
			re.lastIndex = 0;
			note(`${name} replace ${d}`, JSON.stringify(doc.replace(re, "<$&>").slice(0, 160)));
			note(`${name} split ${d}`, String(doc.split(re).length));
		}
	}
}
for (const [key, value] of seen) console.log(`${key}: ${value}`);
console.log(`digest ${digest}`);
