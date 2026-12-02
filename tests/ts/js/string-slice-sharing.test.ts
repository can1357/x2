// Oracle: node string-slice-sharing.test.ts and x2 string-slice-sharing.test.ts print the same stdout.
// Long slices may share their source's storage. They must read, search, compare, hash
// (as Map keys), concatenate and slice again exactly like copies, for one-byte, two-byte and
// astral text, in loops hot enough for the JIT to read their units directly.

function show(s: string): string {
	let out = "";
	for (let i = 0; i < s.length; i++) {
		const c = s.charCodeAt(i);
		out += c >= 0x20 && c < 0x7f ? s[i] : `<${c.toString(16)}>`;
	}
	return out;
}

function digest(s: string): string {
	let hash = 0x811c9dc5;
	for (let i = 0; i < s.length; i++) hash = Math.imul(hash ^ s.charCodeAt(i), 0x01000193) >>> 0;
	return `${s.length}:${hash.toString(16)}`;
}

const SAMPLES = ["ascii text, ", "caf\u00e9 cr\u00e8me, ", "\u8a9e\u6587 mixed, ", "rocket \u{1f680} launch, ", "lone \ud800 half, "];

for (const sample of SAMPLES) {
	const base = sample.repeat(64).slice(0, 600);
	const part = base.slice(5, 500);
	const inner = part.substring(7, 400);
	const tail = part.slice(-200);
	const copy = Array.from({ length: inner.length }, (_, i) => inner[i]).join("");
	const map = new Map([[inner, 1]]);
	console.log(
		show(sample),
		part.length,
		inner.length,
		inner === copy,
		inner === base.slice(12, 405),
		map.get(copy),
		digest(inner),
		digest(tail),
		show(part.slice(-3) + "!"),
		show("<" + inner.slice(0, 3)),
		inner.indexOf(sample.slice(2, 6)),
		part.lastIndexOf(sample.slice(0, 3)),
		inner.startsWith(sample.slice(7, 9), 10),
		part.endsWith(sample.slice(-3)),
		part.charCodeAt(0),
		part.codePointAt(17),
		show(part.at(-1) ?? ""),
		show(inner[3]),
		inner < copy + "x",
		part.split(",").length,
		/m\w+d/.exec(part)?.index ?? -1,
		part.replace(/[aeiou]/g, "").length,
		JSON.stringify(inner.slice(0, 20)) === JSON.stringify(copy.slice(0, 20)),
		show(inner.toUpperCase().slice(0, 6)),
		show([...part.slice(0, 70)].slice(-2).join("")),
	);
}

// A lexer that advances with `rest = rest.slice(n)`, reading the head of each rest by
// index, charCodeAt, startsWith and an anchored regex.
function lex(text: string): string {
	let rest = text;
	let tokens = 0;
	let total = 0;
	const word = /^[^ ,]+/;
	while (rest.length > 0) {
		const c = rest.charCodeAt(0);
		let take: number;
		if (c === 0x20 || c === 0x2c) {
			take = 1;
		} else if (rest.startsWith("rocket")) {
			take = 6;
		} else {
			take = word.exec(rest)?.[0].length ?? 1;
		}
		total = (total * 31 + c + rest.length + rest[take - 1].charCodeAt(0)) % 1_000_000_007;
		rest = rest.slice(take);
		tokens++;
	}
	return `${tokens}:${total}`;
}

for (const sample of SAMPLES) console.log("lex", show(sample), lex(sample.repeat(150)));

// Line suffixes of one document, as a block lexer slices them.
for (const sample of SAMPLES) {
	const doc = Array.from({ length: 80 }, (_, i) => `${i} ${sample}`).join("\n");
	const starts: number[] = [];
	for (let at = 0; at < doc.length; ) {
		starts.push(at);
		const nl = doc.indexOf("\n", at);
		at = nl < 0 ? doc.length : nl + 1;
	}
	let sum = 0;
	for (let round = 0; round < 20; round++) {
		for (const start of starts) {
			const suffix = doc.slice(start);
			sum = (sum + suffix.length + suffix.charCodeAt(1) + (/^\d+ /.test(suffix) ? 1 : 0) + suffix.indexOf("\n")) % 1_000_000_007;
		}
	}
	console.log("suffixes", show(sample), starts.length, sum);
}

// Appending to a slice or to a growing string never changes an earlier slice of it.
let grown = "abcdefgh".repeat(8);
const saved: string[] = [];
for (let i = 0; i < 64; i++) {
	grown += "abcdefgh";
	if (i % 16 === 0) saved.push(grown.slice(3, -2));
}
const extended = saved.map((s) => s + "!");
console.log(saved.map((s) => s.length).join(","), saved.map((s) => s.slice(0, 5) + s.slice(-3)).join(","), grown.slice(-10));
console.log(extended.map((s) => s.slice(-4)).join(","), saved.map(digest).join(" "));
