// Oracle: node regexp-call-shapes.test.ts and x2 regexp-call-shapes.test.ts print the same stdout.
// The call shapes of a markdown lexer's regexes, hot enough for compiled traces: anchored and
// sticky `test`/`exec` that fail on their first character (and then stop failing), `lastIndex`
// reset and resumed, one-byte, two-byte, astral and sliced subjects, case-folded and Latin-1
// first characters, global class scans, searches that need a byte the subject lacks, match
// groups cut from the subject, and a non-global `replace` by a literal (with `$` patterns and
// a `lastIndex` whose `valueOf` runs).

function show(m: RegExpExecArray | null): string {
	if (m === null) return "null";
	return `@${m.index}[${Array.from(m, (s) => (s === undefined ? "u" : JSON.stringify(s))).join(",")}]`;
}

const QUOTE = /^ {0,3}>/;
const DIGIT = /^\d/;
const KAY = /^k/i;
const ACUTE = /^\u00e9t\u00e9/;
const BREAK = /^(?: {2,}|\\)\n/;
const MATH = / {0,3}(\$\$|\\\[)[ \t]*(\r?\n|$)/y;
const STICKY_WORD = /([a-z]+)-/y;
const TOKEN = /[\\`<[!*_~\n]/g;
const DISPLAY = /(?:^|\n)[ \t>]*(?:\$\$|\\\[|\\begin\{)/;
const FENCE = /\n[ \t]*(?:`{3,}|~{3,})[ \t]*\n?$/;
const LIST = /^( {0,3})((?:[*+-])|(?:\d{1,9}[.)]))(?:[ \t]+|(?=\n|$))(.*?)(?:\n|$)$/;
const STRIP = /^ {0,3}>[ \t]?/;
const PIPE = /\\\|/g;

const base = [
	"plain line of prose", "> quoted", "   > deep quote", "    > too deep", "1. item", "x", "", "k is for kay", "Kelvin",
	"\u00e9t\u00e9 chaud", "\u00e9cole", "  \nbreak", "\\\nbreak", "$$\nmath", " \\[  \n", "  $$", "word-rest",
	"\u8a9e text", "\u{1f600} emoji", "> \u{1f600}", "a\\|b\\|c", "text with $ and \\ in it", "- list item\n",
	"para\n```\n", "para\n  ~~~~  \n", "math\n> $$ here", "\\begin{x}", "no specials here at all",
];
const sliced = base.map((s) => ("#".repeat(80) + s).slice(80));
const subjects = [...base, ...sliced];

let digest = 0;
const seen = new Map<string, string>();
function note(key: string, value: string): void {
	if (!seen.has(key)) seen.set(key, value);
	else if (seen.get(key) !== value) seen.set(key, `${seen.get(key)} != ${value}`);
	for (let i = 0; i < value.length; i++) digest = (digest * 31 + value.charCodeAt(i)) >>> 0;
}

for (let round = 0; round < 300; round++) {
	for (let i = 0; i < subjects.length; i++) {
		const s = subjects[i]!;
		note(`quote ${i}`, String(QUOTE.test(s)));
		note(`digit ${i}`, String(DIGIT.test(s)));
		note(`kay ${i}`, String(KAY.test(s)));
		note(`acute ${i}`, show(ACUTE.exec(s)));
		note(`break ${i}`, show(BREAK.exec(s)));
		const at = round % 5;
		MATH.lastIndex = at;
		const m = MATH.exec(s);
		note(`math ${i} ${at}`, `${show(m)} ${MATH.lastIndex}`);
		STICKY_WORD.lastIndex = round % 3 === 0 ? -1 : at;
		note(`word ${i} ${round % 3} ${at}`, `${STICKY_WORD.test(s)} ${STICKY_WORD.lastIndex}`);
		TOKEN.lastIndex = at;
		note(`token ${i} ${at}`, `${TOKEN.test(s)} ${TOKEN.lastIndex}`);
		note(`display ${i}`, String(DISPLAY.test(s)));
		note(`fence ${i}`, String(FENCE.test(s)));
		const list = LIST.exec(s);
		note(`list ${i}`, list === null ? "null" : `${show(list)} ${list[3]!.length} ${list.input === s}`);
		note(`strip ${i}`, s.replace(STRIP, ""));
		note(`strip$ ${i}`, s.replace(STRIP, "[$&]"));
		note(`pipe ${i}`, s.replace(PIPE, "|"));
	}
}
let valueOfCalls = 0;
const counted = /^ {0,3}>/;
counted.lastIndex = { valueOf() { valueOfCalls++; return 0; } } as unknown as number;
for (let i = 0; i < 50; i++) note(`counted ${i % 3}`, subjects[i % 3]!.replace(counted, ""));
const same = /quote/;
note("same", "> quote".replace(same, "quote"));
console.log(`valueOf ${valueOfCalls}`);
for (const [key, value] of seen) console.log(`${key}: ${value}`);
console.log(`digest ${digest}`);
