// Oracle: node regexp-engine-paths.test.ts and x2 regexp-engine-paths.test.ts print the same stdout.
// The per-call entries of the regex engine, run hot enough for its native tier: anchored and
// sticky searches whose first character rejects or starts a match, captures, lazy runs
// before `$` (with and without `m`), patterns that can match empty, and global scans.

function show(m: RegExpExecArray | null): string {
	if (m === null) return "null";
	return `@${m.index}[${Array.from(m, (s) => (s === undefined ? "u" : JSON.stringify(s))).join(",")}]`;
}

const LIST = /^( {0,3})((?:[*+-])|(?:\d{1,9}[.)]))(?:[ \t]+|(?=\n|$))(.*?)(?:\n|$)$/;
const ESCAPE = /^\\([!"#$%&'()*+,\-./:;<=>?@[\\\]^_`{|}~])/;
const HEADING = /^ {0,3}(#{1,6})(?:[ \t]+|$)(.*?)(?:\n|$)$/;
const LINES = /^(.*?)$/gm;
const LAZY_END = /(\w+?)(?:px|em|$)/g;
const STICKY_WORD = /(\w+?)(?=,|$)/y;
const STICKY_MARK = /([*_]+?)(\w*)/y;
const EMPTY = /^(?:x|)(y?)/;
const HEAD_M = /^#{1,6} (.*?)$/gm;
const INLINE = /^[^\\<!\[`*_~]+?(?=[\\<!\[`*_~]|$)/;

const lines = [
	"- item text here\n", "* starred", "   + spaced item\n", "1. ordered\n", "12) closing paren", "    - too deep\n",
	"not a list\n", "-no space", "-", "- multi\nline\n", "## Heading two\n", "#Not heading", "####### seven\n",
	"\\* escaped star", "\\q not an escape", "plain *emph* text", "", "x", "xy", "yy",
];

let digest = 0;
const seen = new Map<string, string>();
for (let round = 0; round < 400; round++) {
	for (const line of lines) {
		const parts = [LIST, ESCAPE, HEADING, EMPTY, INLINE].map((re) => show(re.exec(line)));
		const key = `${line}|${parts.join("|")}`;
		if (round === 0) seen.set(line, parts.join(" "));
		else if (seen.get(line) !== parts.join(" ")) throw new Error(`unstable: ${key}`);
		digest = (digest * 31 + key.length) % 1_000_000_007;
	}
}
for (const [line, parts] of seen) console.log(JSON.stringify(line), parts);
console.log("digest", digest);

const doc = "# Title\nfirst line\n- item one\n\n## Sub *x*\nlast 12px 3em tail";
for (const re of [LINES, LAZY_END, HEAD_M]) {
	const found: string[] = [];
	for (let round = 0; round < 200; round++) {
		re.lastIndex = 0;
		let m: RegExpExecArray | null;
		const now: string[] = [];
		while ((m = re.exec(doc)) !== null) {
			now.push(show(m));
			if (m[0] === "") re.lastIndex++;
		}
		if (round === 0) found.push(...now);
	}
	console.log(String(re), found.join(" "));
}

const csv = "alpha,beta,,gamma *x__y* end";
for (const re of [STICKY_WORD, STICKY_MARK]) {
	const rows: string[] = [];
	for (let round = 0; round < 200; round++) {
		for (let at = 0; at <= csv.length; at++) {
			re.lastIndex = at;
			const m = re.exec(csv);
			const row = `${at}:${show(m)}->${re.lastIndex}`;
			if (round === 0) rows.push(row);
			re.lastIndex = at;
			if (re.test(csv) !== (m !== null)) throw new Error(`test disagrees at ${at}`);
		}
	}
	console.log(String(re), rows.join(" "));
}
