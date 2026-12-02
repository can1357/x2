// Oracle: node regexp-astral-subjects.test.ts and x2 regexp-astral-subjects.test.ts print the same stdout.
// RegExp and String.prototype methods on subjects holding astral characters (stored as
// four-byte strings) and lone surrogates, at offsets before, inside and after each pair.

function show(s: string | undefined | null): string {
	if (s === undefined) return "undefined";
	if (s === null) return "null";
	let out = "";
	for (let i = 0; i < s.length; i++) {
		const c = s.charCodeAt(i);
		out += c >= 0x20 && c < 0x7f ? s[i] : `<${c.toString(16)}>`;
	}
	return `"${out}"`;
}

function showMatch(m: RegExpExecArray | RegExpMatchArray | null): string {
	if (m === null) return "null";
	let groups = "";
	if (m.groups) {
		const named: string[] = [];
		for (const k in m.groups) named.push(`${k}:${show(m.groups[k])}`);
		groups = ` groups=${named.join(",")}`;
	}
	const indices = "indices" in m && m.indices ? ` indices=${JSON.stringify(m.indices)}` : "";
	return `@${m.index} [${Array.from(m, show).join(",")}]${groups}${indices}`;
}

const SUBJECTS: string[] = [
	"ab😀cd",
	"😀",
	"x😀y🚀z\uD800w\uDC00v😀",
	"\uDC00\uD800😀\uD83D",
	"a\uD83Db😀\uDE00c",
	"😀😀😀 tail",
	"lead ascii text then 🚀 rocket\nsecond line 😀\n- item\n\nlast",
	`${"long prefix ".repeat(20)}🚀${" mid ".repeat(20)}😀\uD800${" end".repeat(10)}`,
];

const PATTERNS: RegExp[] = [
	/./, /./u, /./v, /[\uD800-\uDBFF]/, /[\uD800-\uDBFF]/u, /[\uDC00-\uDFFF]/, /\uDE00/, /\uDE00/u,
	/\uD83D/, /\uD83D/u, /😀/, /😀/u, /[😀🚀]/v, /[^a]/, /[^a]/u, /^./, /^./u, /^[\s\S]{3}/, /^.{3}/u,
	/(.)(.)/, /(.)(.)/u, /(?<=😀)./u, /(?<=\uDE00)./, /(?<!a)c/, /\b\w+/, /(?:)/, /$/, /x|$/,
	/(\S)\1/, /(.)\1/u, /(?<first>\S)(?<second>\S)/, /\p{Emoji_Presentation}/u, /[\p{L}--[a-z]]/v,
	/^\s*$/m, /^ {0,3}([-*_])[ \t]*(?:\1[ \t]*){2,}(?:\n+|$)/, /d/i, /[A-Z]/i, /\W/, /\S+$/,
];

function variants(re: RegExp): RegExp[] {
	const base = re.flags.replace(/[gy]/g, "");
	return [new RegExp(re.source, base), new RegExp(re.source, `${base}g`), new RegExp(re.source, `${base}y`), new RegExp(re.source, `${base}gd`)];
}

/** Every offset of a short subject; around each surrogate and the ends of a long one. */
function offsets(s: string): number[] {
	if (s.length <= 24) return Array.from({ length: s.length + 2 }, (_, i) => i);
	const out = new Set([0, 1, s.length - 1, s.length, s.length + 1]);
	for (let i = 0; i < s.length; i++) {
		const c = s.charCodeAt(i);
		if (c >= 0xd800 && c < 0xe000) for (let d = -1; d <= 2; d++) out.add(i + d);
	}
	return [...out].sort((a, b) => a - b);
}

/** A long subject's results as their length and FNV-1a hash, to keep the output small. */
function digest(text: string): string {
	let hash = 0x811c9dc5;
	for (let i = 0; i < text.length; i++) hash = Math.imul(hash ^ text.charCodeAt(i), 0x01000193) >>> 0;
	return `#${text.length}:${hash.toString(16)}`;
}

for (const [si, s] of SUBJECTS.entries()) {
	const long = s.length > 24;
	const out = (label: string, ...parts: unknown[]) => {
		const text = parts.join(" ");
		console.log(label, long ? digest(text) : text);
	};
	const template = long ? "[$&|$1]" : "[$&|$1|$`|$']";
	console.log(`== subject ${si} ${show(s)} length=${s.length}`);
	for (const pattern of PATTERNS) {
		for (const re of variants(pattern)) {
			const tag = `${re}`;
			const lines: string[] = [];
			for (const at of re.global || re.sticky ? offsets(s) : [0, 1]) {
				re.lastIndex = at;
				const m = re.exec(s);
				lines.push(`${at}:${showMatch(m)}->${re.lastIndex}`);
				re.lastIndex = at;
				lines.push(`t${re.test(s)}->${re.lastIndex}`);
			}
			out(tag, lines.join(" "));
			re.lastIndex = 0;
			out(
				"  search", s.search(re),
				"match", re.global ? (s.match(re)?.map(show).join(",") ?? "null") : showMatch(s.match(re)),
				"split", s.split(re).map(show).join(","), s.split(re, 2).map(show).join(","),
			);
			if (re.global) {
				out("  matchAll", Array.from(s.matchAll(re), showMatch).join(" "));
			}
			re.lastIndex = 0;
			out("  replace", show(s.replace(re, template)), show(s.replace(re, "<$<first>>")));
			re.lastIndex = 0;
			const calls: string[] = [];
			const replaced = s.replace(re, (...args: unknown[]) => {
				const named = typeof args[args.length - 1] === "object";
				const offset = args[args.length - (named ? 3 : 2)];
				const captures = args.slice(0, args.length - (named ? 3 : 2)) as (string | undefined)[];
				calls.push(`${captures.map(show).join(",")}@${offset}`);
				return "😀";
			});
			out("  replace(fn)", show(replaced), calls.join(" "), re.lastIndex);
			if (re.global) {
				out("  replaceAll", show(s.replaceAll(re, "\uD800$&")));
			}
		}
	}
}

// Anchored searches over every suffix of a long subject, as a block lexer does.
const doc = SUBJECTS[6] + SUBJECTS[7] + SUBJECTS[2];
const anchored = [/^ {0,3}(#{1,6})(?:[ \t]+|$)/, /^[^\n]+/, /^\n+/, /^[\s\S]{0,4}/, /^(?:[^\n]*\n)?[ \t]{0,3}\\begin/];
const sticky = [/[^\n]+/y, /\s+/y, /[\s\S]/y, /[\s\S]/uy, /(?:)/y];
for (let at = 0; at <= doc.length; at++) {
	const rest = doc.slice(at);
	const parts = anchored.map((re) => {
		const m = re.exec(rest);
		return m ? m[0].length : -1;
	});
	for (const re of sticky) {
		re.lastIndex = at;
		const m = re.exec(doc);
		parts.push(m ? m[0].length : -1, re.lastIndex);
	}
	parts.push(rest.length, rest.charCodeAt(0), rest.charCodeAt(rest.length - 1), rest.codePointAt(0) ?? -1);
	console.log("suffix", at, parts.join(","));
}

// String.prototype methods at every offset.
for (const s of SUBJECTS) {
	const needles = ["😀", "\uD83D", "\uDE00", "a", "c", "", "\uD800", "😀c", "y🚀"];
	for (const needle of needles) {
		const row: (string | number | boolean)[] = [];
		for (const at of [-1, ...offsets(s)]) {
			row.push(s.indexOf(needle, at), s.lastIndexOf(needle, at), s.includes(needle, at), s.startsWith(needle, at), s.endsWith(needle, at));
		}
		console.log(show(s), show(needle), row.join(","));
		console.log(" ", show(s.replace(needle, "[$&]")), show(s.replaceAll(needle, "|")), s.split(needle).map(show).join(","));
	}
	const sliced: string[] = [];
	for (const a of offsets(s)) {
		for (const b of offsets(s)) {
			if (b < a) continue;
			const piece = s.slice(a, b);
			sliced.push(`${piece.length}:${piece.charCodeAt(0)}:${piece.charCodeAt(piece.length - 1)}:${piece.codePointAt(piece.length - 1)}`);
		}
		const suffix = s.substring(a);
		sliced.push(`${suffix.length}/${suffix.at(-1)?.charCodeAt(0)}/${suffix.indexOf("😀")}`);
	}
	console.log(" slices", sliced.join(" "));
	console.log(" pad", show(s.padStart(s.length + 3, "😀")), show(s.padEnd(s.length + 4, "\uDE00😀")), show(s.padStart(s.length + 1, "😀")));
}

// UTF-16 code-unit order, not code-point order.
const ordered = ["\uFF61", "😀", "\uD83D", "\uD83D\uDE01", "😀a", "😀\uFF61", "a😀", "a\uFF61", "\uE000", "\uDBFF\uDFFF", ""];
console.log(ordered.slice().sort().map(show).join(" "));
for (const a of ordered) {
	console.log(show(a), ordered.map((b) => (a < b ? "<" : a > b ? ">" : "=")).join(""));
}
