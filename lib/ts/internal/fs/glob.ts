// internal:fs/glob — glob matching for `path.matchesGlob` (Node's `matchGlobPattern`).
//
// Node matches with its bundled minimatch using the options
// `{ nocase: isMacOS || isWindows, windowsPathsNoEscape: true, nonegate: true,
// nocomment: true, optimizationLevel: 2, platform, nocaseMagicOnly: true }`.
// This is a port of the parts of minimatch those options reach: brace expansion
// (brace-expansion, balanced-match), slash splitting, the optimization-level-2
// pre-processing, `matchOne` with globstar handling and the win32 drive rules, and
// segment compilation (`*`, `?`, `[...]` classes, extglobs `@() *() +() ?() !()`,
// leading-dot rules). Because of `windowsPathsNoEscape` a backslash in a pattern is
// always a path separator, so patterns have no escapes.
//
// minimatch: Copyright (c) 2011-2023 Isaac Z. Schlueter and Contributors. ISC License.
// brace-expansion: Copyright (c) 2013 Julian Gruber. MIT License.
// balanced-match: Copyright (c) 2013 Julian Gruber. MIT License.
//
// Permission to use, copy, modify, and/or distribute this software for any
// purpose with or without fee is hereby granted, provided that the above
// copyright notice and this permission notice appear in all copies.
//
// THE SOFTWARE IS PROVIDED "AS IS" AND THE AUTHOR DISCLAIMS ALL WARRANTIES
// WITH REGARD TO THIS SOFTWARE INCLUDING ALL IMPLIED WARRANTIES OF
// MERCHANTABILITY AND FITNESS. IN NO EVENT SHALL THE AUTHOR BE LIABLE FOR
// ANY SPECIAL, DIRECT, INDIRECT, OR CONSEQUENTIAL DAMAGES OR ANY DAMAGES
// WHATSOEVER RESULTING FROM LOSS OF USE, DATA OR PROFITS, WHETHER IN AN
// ACTION OF CONTRACT, NEGLIGENCE OR OTHER TORTIOUS ACTION, ARISING OUT OF OR
// IN CONNECTION WITH THE USE OR PERFORMANCE OF THIS SOFTWARE.
//
// Divergence: POSIX classes use Python `re` Unicode categories where they exist
// (`[:alpha:]` letters, `[:digit:]`, `[:space:]`, `[:word:]`); `[:lower:]`,
// `[:upper:]`, `[:punct:]` and `[:blank:]` cover ASCII and Latin-1 only, since the
// regex engine has no `\p{...}` property escapes.

import * as sys from "py:sys";
import { validateString } from "internal:validators";

const isWindows = sys.platform === "win32";
const isMacOS = sys.platform === "darwin";

/** Marker for a `**` path portion. */
export const GLOBSTAR = { globstar: true };

type Part = string | RegExp | typeof GLOBSTAR | false;
export type GlobPattern = Part[];

// ---------------------------------------------------------------------------------------
// balanced-match / brace-expansion
// ---------------------------------------------------------------------------------------

function balancedRange(a: string, b: string, str: string): number[] | undefined {
	let begs: number[];
	let beg: number | undefined;
	let left: number;
	let right: number | undefined;
	let result: number[] | undefined;
	let ai = str.indexOf(a);
	let bi = str.indexOf(b, ai + 1);
	let i = ai;
	if (ai >= 0 && bi > 0) {
		if (a === b) return [ai, bi];
		begs = [];
		left = str.length;
		while (i >= 0 && !result) {
			if (i === ai) {
				begs.push(i);
				ai = str.indexOf(a, i + 1);
			} else if (begs.length === 1) {
				const r = begs.pop();
				if (r !== undefined) result = [r, bi];
			} else {
				beg = begs.pop();
				if (beg !== undefined && beg < left) {
					left = beg;
					right = bi;
				}
				bi = str.indexOf(b, i + 1);
			}
			i = ai < bi && ai >= 0 ? ai : bi;
		}
		if (begs.length && right !== undefined) result = [left, right];
	}
	return result;
}

interface Balanced {
	pre: string;
	body: string;
	post: string;
}

function balanced(str: string): Balanced | undefined {
	const r = balancedRange("{", "}", str);
	if (!r) return undefined;
	return { pre: str.slice(0, r[0]), body: str.slice(r[0] + 1, r[1]), post: str.slice(r[1] + 1) };
}

const escSlash = "\u0000SLASH\u0000";
const escOpen = "\u0000OPEN\u0000";
const escClose = "\u0000CLOSE\u0000";
const escComma = "\u0000COMMA\u0000";
const escPeriod = "\u0000PERIOD\u0000";
const EXPANSION_MAX = 100000;

function numeric(str: string): number {
	return !Number.isNaN(Number(str)) ? Number.parseInt(str, 10) : str.charCodeAt(0);
}

function escapeBraces(str: string): string {
	return str.replaceAll("\\\\", escSlash).replaceAll("\\{", escOpen).replaceAll("\\}", escClose).replaceAll("\\,", escComma).replaceAll("\\.", escPeriod);
}

function unescapeBraces(str: string): string {
	return str.replaceAll(escSlash, "\\").replaceAll(escOpen, "{").replaceAll(escClose, "}").replaceAll(escComma, ",").replaceAll(escPeriod, ".");
}

function parseCommaParts(str: string): string[] {
	if (!str) return [""];
	const m = balanced(str);
	if (!m) return str.split(",");
	const p = m.pre.split(",");
	p[p.length - 1] += `{${m.body}}`;
	const postParts = parseCommaParts(m.post);
	if (m.post.length) {
		p[p.length - 1] += postParts.shift();
		p.push(...postParts);
	}
	return p;
}

function braceExpandAll(str: string): string[] {
	if (!str) return [];
	if (str.slice(0, 2) === "{}") str = `\\{\\}${str.slice(2)}`;
	return expandBraces(escapeBraces(str), EXPANSION_MAX, true).map(unescapeBraces);
}

function expandBraces(str: string, max: number, isTop: boolean): string[] {
	const expansions: string[] = [];
	const m = balanced(str);
	if (!m) return [str];
	const pre = m.pre;
	const post = m.post.length ? expandBraces(m.post, max, false) : [""];
	if (/\$$/.test(m.pre)) {
		for (let k = 0; k < post.length && k < max; k++) expansions.push(`${pre}{${m.body}}${post[k]}`);
		return expansions;
	}
	const isNumericSequence = /^-?\d+\.\.-?\d+(?:\.\.-?\d+)?$/.test(m.body);
	const isAlphaSequence = /^[a-zA-Z]\.\.[a-zA-Z](?:\.\.-?\d+)?$/.test(m.body);
	const isSequence = isNumericSequence || isAlphaSequence;
	const isOptions = m.body.indexOf(",") >= 0;
	if (!isSequence && !isOptions) {
		if (/,(?!,).*\}/.test(m.post)) return expandBraces(`${m.pre}{${m.body}${escClose}${m.post}`, max, true);
		return [str];
	}
	let n: string[];
	if (isSequence) {
		n = m.body.split(/\.\./);
	} else {
		n = parseCommaParts(m.body);
		if (n.length === 1) {
			n = expandBraces(n[0], max, false).map((el) => `{${el}}`);
			if (n.length === 1) return post.map((p) => m.pre + n[0] + p);
		}
	}
	const N: string[] = [];
	if (isSequence) {
		const x = numeric(n[0]);
		const y = numeric(n[1]);
		const width = Math.max(n[0].length, n[1].length);
		let incr = n.length === 3 ? Math.max(Math.abs(numeric(n[2])), 1) : 1;
		const reverse = y < x;
		if (reverse) incr *= -1;
		const pad = n.some((el) => /^-?0\d/.test(el));
		for (let i = x; reverse ? i >= y : i <= y; i += incr) {
			let c: string;
			if (isAlphaSequence) {
				c = String.fromCharCode(i);
				if (c === "\\") c = "";
			} else {
				c = String(i);
				if (pad) {
					const need = width - c.length;
					if (need > 0) {
						const z = "0".repeat(need);
						c = i < 0 ? `-${z}${c.slice(1)}` : z + c;
					}
				}
			}
			N.push(c);
		}
	} else {
		for (let j = 0; j < n.length; j++) N.push(...expandBraces(n[j], max, false));
	}
	for (let j = 0; j < N.length; j++) {
		for (let k = 0; k < post.length && expansions.length < max; k++) {
			const expansion = pre + N[j] + post[k];
			if (!isTop || isSequence || expansion) expansions.push(expansion);
		}
	}
	return expansions;
}

// ---------------------------------------------------------------------------------------
// Segment compilation
// ---------------------------------------------------------------------------------------

const posixClasses: { [name: string]: string } = {
	"[:alnum:]": "[^\\W_]",
	"[:alpha:]": "[^\\W\\d_]",
	"[:ascii:]": "[\\x00-\\x7f]",
	"[:blank:]": "[ \\t\\xa0]",
	"[:cntrl:]": "[\\x00-\\x1f\\x7f-\\x9f]",
	"[:digit:]": "\\d",
	"[:graph:]": "[^\\s\\x00-\\x1f\\x7f-\\x9f]",
	"[:lower:]": "[a-z\\xdf-\\xf6\\xf8-\\xff]",
	// minimatch maps [:print:] to \p{C}; kept as the control-character class.
	"[:print:]": "[\\x00-\\x1f\\x7f-\\x9f]",
	"[:punct:]": "[!-#%-*,-/:;?@\\[-\\]_{}\\xa1\\xa7\\xab\\xb6\\xb7\\xbb\\xbf]",
	"[:space:]": "\\s",
	"[:upper:]": "[A-Z\\xc0-\\xd6\\xd8-\\xde]",
	"[:word:]": "\\w",
	"[:xdigit:]": "[A-Fa-f0-9]",
};

function regexpEscape(s: string): string {
	return s.replace(/[-[\]{}()*+?.,\\^$|#\s]/g, "\\$&");
}

function classEscape(s: string): string {
	return s.replace(/[\[\]\\^-]/g, "\\$&");
}

interface ClassResult {
	src: string;
	magic: boolean;
	consumed: number;
}

/** minimatch's `parseClass`: `glob[pos] === "["`; `consumed` is 0 when there is no closing `]`. */
function parseClass(glob: string, pos: number): ClassResult {
	const ranges: string[] = [];
	const frags: string[] = [];
	let i = pos + 1;
	let sawStart = false;
	let negate = false;
	let endPos = pos;
	let rangeStart = "";
	outer: while (i < glob.length) {
		const c = glob.charAt(i);
		if ((c === "!" || c === "^") && i === pos + 1) {
			negate = true;
			i++;
			continue;
		}
		if (c === "]" && sawStart) {
			endPos = i + 1;
			break;
		}
		sawStart = true;
		if (c === "[") {
			for (const cls in posixClasses) {
				if (glob.startsWith(cls, i)) {
					if (rangeStart) return { src: "$.", magic: true, consumed: glob.length - pos };
					i += cls.length;
					frags.push(posixClasses[cls]);
					continue outer;
				}
			}
		}
		if (rangeStart) {
			if (c > rangeStart) ranges.push(`${classEscape(rangeStart)}-${classEscape(c)}`);
			else if (c === rangeStart) ranges.push(classEscape(c));
			rangeStart = "";
			i++;
			continue;
		}
		if (glob.startsWith("-]", i + 1)) {
			ranges.push(classEscape(`${c}-`));
			i += 2;
			continue;
		}
		if (glob.startsWith("-", i + 1)) {
			rangeStart = c;
			i += 2;
			continue;
		}
		ranges.push(classEscape(c));
		i++;
	}
	if (endPos < i) return { src: "", magic: false, consumed: 0 };
	if (!ranges.length && !frags.length) return { src: "$.", magic: true, consumed: glob.length - pos };
	if (frags.length === 0 && ranges.length === 1 && /^\\?.$/.test(ranges[0]) && !negate) {
		const r = ranges[0].length === 2 ? ranges[0].slice(-1) : ranges[0];
		return { src: regexpEscape(r), magic: false, consumed: endPos - pos };
	}
	const alternatives = ranges.length ? [`[${ranges.join("")}]`, ...frags] : frags;
	const union = alternatives.length === 1 ? alternatives[0] : `(?:${alternatives.join("|")})`;
	return { src: negate ? `(?:(?!${union})[^/])` : union, magic: true, consumed: endPos - pos };
}

interface Compiled {
	src: string;
	magic: boolean;
	/** The first emitted token: "dot" (literal leading "."), "magic", "literal" or "" (empty). */
	start: string;
}

const extglobTypes = "@*+?!";

/** Index of the `)` closing the extglob opened at `open` (`glob[open] === "("`), or -1. */
function findExtglobEnd(glob: string, open: number): number {
	let depth = 0;
	for (let i = open; i < glob.length; i++) {
		const c = glob[i];
		if (c === "[") {
			const cls = parseClass(glob, i);
			if (cls.consumed > 0) {
				i += cls.consumed - 1;
				continue;
			}
		}
		if (c === "(") depth++;
		else if (c === ")") {
			depth--;
			if (depth === 0) return i;
		}
	}
	return -1;
}

/** Splits an extglob body on top-level `|`. */
function splitAlternatives(body: string): string[] {
	const parts: string[] = [];
	let depth = 0;
	let start = 0;
	for (let i = 0; i < body.length; i++) {
		const c = body[i];
		if (c === "(") depth++;
		else if (c === ")") depth--;
		else if (c === "|" && depth === 0) {
			parts.push(body.slice(start, i));
			start = i + 1;
		}
	}
	parts.push(body.slice(start));
	return parts;
}

function startGuard(compiled: Compiled): string {
	if (compiled.start === "dot") return "(?!\\.\\.?(?:$|/))";
	if (compiled.start === "magic") return "(?!\\.)";
	return "";
}

/** Compiles one path portion (no `/`) to regex source. */
function compileSegment(glob: string): Compiled {
	let src = "";
	let magic = false;
	let start = "";
	let i = 0;
	while (i < glob.length) {
		const c = glob[i];
		if (extglobTypes.includes(c) && glob[i + 1] === "(") {
			const end = findExtglobEnd(glob, i + 1);
			if (end !== -1) {
				const alternatives = splitAlternatives(glob.slice(i + 2, end)).map(compileSegment);
				const first = start === "";
				const body = alternatives.map((a) => (first ? startGuard(a) : "") + a.src).join("|");
				const rest = compileSegment(glob.slice(end + 1)).src;
				const anyDot = alternatives.some((a) => a.start === "dot");
				const guard = first && !anyDot ? "(?!\\.)" : "";
				switch (c) {
					case "@":
						src += `${guard}(?:${body})`;
						break;
					case "?":
						src += `${guard}(?:${body})?`;
						break;
					case "*":
						src += `${guard}(?:${body})*`;
						break;
					case "+":
						src += `${guard}(?:${body})+`;
						break;
					default:
						src += `(?:(?!(?:${alternatives.map((a) => a.src).join("|")})${rest}$)${first ? "(?!\\.)" : ""}[^/]*?)`;
						break;
				}
				magic = true;
				if (first) start = "extglob";
				i = end + 1;
				continue;
			}
		}
		if (c === "*") {
			if (start === "") start = "magic";
			src += "[^/]*?";
			magic = true;
			i++;
			continue;
		}
		if (c === "?") {
			if (start === "") start = "magic";
			src += "[^/]";
			magic = true;
			i++;
			continue;
		}
		if (c === "[") {
			const cls = parseClass(glob, i);
			if (cls.consumed > 0) {
				if (start === "") start = cls.magic ? "magic" : cls.src === "\\." ? "dot" : "literal";
				src += cls.src;
				magic = magic || cls.magic;
				i += cls.consumed;
				continue;
			}
		}
		if (start === "") start = c === "." ? "dot" : "literal";
		src += regexpEscape(c);
		i++;
	}
	return { src, magic, start };
}

/** minimatch's `parse` for one portion under the fixed `matchesGlob` options. */
function parsePart(pattern: string, nocase: boolean): Part {
	if (pattern === "**") return GLOBSTAR;
	if (pattern === "") return "";
	if (/^\*+$/.test(pattern)) return /^(?!\.)[^/]+$/;
	const compiled = compileSegment(pattern);
	if (!compiled.magic) {
		// Literal portion (classes like `[x]` reduce to their character).
		return pattern.replace(/\[([^/\\])\]/g, "$1");
	}
	const guard = compiled.start === "extglob" ? "" : startGuard(compiled);
	return new RegExp(`^${guard}${compiled.src}$`, nocase ? "i" : "");
}

// ---------------------------------------------------------------------------------------
// Minimatch
// ---------------------------------------------------------------------------------------

function slashSplit(p: string, windows: boolean): string[] {
	if (windows && /^\/\/[^/]+/.test(p)) return ["", ...p.split(/\/+/)];
	return p.split(/\/+/);
}

function firstPhasePreProcess(globParts: string[][]): string[][] {
	let didSomething = false;
	do {
		didSomething = false;
		for (let n = 0; n < globParts.length; n++) {
			const parts = globParts[n];
			let gs = -1;
			while (-1 !== (gs = parts.indexOf("**", gs + 1))) {
				let gss = gs;
				while (parts[gss + 1] === "**") gss++;
				if (gss > gs) parts.splice(gs + 1, gss - gs);
				const next = parts[gs + 1];
				const p = parts[gs + 2];
				const p2 = parts[gs + 3];
				if (next !== "..") continue;
				if (!p || p === "." || p === ".." || !p2 || p2 === "." || p2 === "..") continue;
				didSomething = true;
				parts.splice(gs, 1);
				const other = parts.slice(0);
				other[gs] = "**";
				globParts.push(other);
				gs--;
			}
			for (let i = 1; i < parts.length - 1; i++) {
				const p = parts[i];
				if (i === 1 && p === "" && parts[0] === "") continue;
				if (p === "." || p === "") {
					didSomething = true;
					parts.splice(i, 1);
					i--;
				}
			}
			if (parts[0] === "." && parts.length === 2 && (parts[1] === "." || parts[1] === "")) {
				didSomething = true;
				parts.pop();
			}
			let dd = 0;
			while (-1 !== (dd = parts.indexOf("..", dd + 1))) {
				const p = parts[dd - 1];
				if (p && p !== "." && p !== ".." && p !== "**") {
					didSomething = true;
					const needDot = dd === 1 && parts[dd + 1] === "**";
					if (needDot) parts.splice(dd - 1, 2, ".");
					else parts.splice(dd - 1, 2);
					if (parts.length === 0) parts.push("");
					dd -= 2;
				}
			}
		}
	} while (didSomething);
	return globParts;
}

function partsMatch(a: string[], b: string[]): string[] | false {
	let ai = 0;
	let bi = 0;
	const result: string[] = [];
	let which = "";
	while (ai < a.length && bi < b.length) {
		if (a[ai] === b[bi]) {
			result.push(which === "b" ? b[bi] : a[ai]);
			ai++;
			bi++;
		} else if (a[ai] === "**" && b[bi] === a[ai + 1]) {
			result.push(a[ai]);
			ai++;
		} else if (b[bi] === "**" && a[ai] === b[bi + 1]) {
			result.push(b[bi]);
			bi++;
		} else if (a[ai] === "*" && b[bi] && !b[bi].startsWith(".") && b[bi] !== "**") {
			if (which === "b") return false;
			which = "a";
			result.push(a[ai]);
			ai++;
			bi++;
		} else if (b[bi] === "*" && a[ai] && !a[ai].startsWith(".") && a[ai] !== "**") {
			if (which === "a") return false;
			which = "b";
			result.push(b[bi]);
			ai++;
			bi++;
		} else {
			return false;
		}
	}
	return a.length === b.length && result;
}

function secondPhasePreProcess(globParts: string[][]): string[][] {
	for (let i = 0; i < globParts.length - 1; i++) {
		for (let j = i + 1; j < globParts.length; j++) {
			const matched = partsMatch(globParts[i], globParts[j]);
			if (matched) {
				globParts[i] = [];
				globParts[j] = matched;
				break;
			}
		}
	}
	return globParts.filter((gs) => gs.length);
}

function levelTwoFileOptimize(parts: string[], windows: boolean): string[] {
	let didSomething = false;
	do {
		didSomething = false;
		for (let i = 1; i < parts.length - 1; i++) {
			const p = parts[i];
			if (i === 1 && p === "" && parts[0] === "") continue;
			if (p === "." || p === "") {
				didSomething = true;
				parts.splice(i, 1);
				i--;
			}
		}
		if (parts[0] === "." && parts.length === 2 && (parts[1] === "." || parts[1] === "")) {
			didSomething = true;
			parts.pop();
		}
		let dd = 0;
		while (-1 !== (dd = parts.indexOf("..", dd + 1))) {
			const p = parts[dd - 1];
			if (p && p !== "." && p !== ".." && p !== "**" && !(windows && /^[a-z]:$/i.test(p))) {
				didSomething = true;
				parts.splice(dd - 1, 2);
				dd -= 2;
			}
		}
	} while (didSomething);
	return parts.length === 0 ? [""] : parts;
}

function isDotLike(f: string): boolean {
	return f === "." || f === ".." || f.startsWith(".");
}

function testPart(p: Part, f: string): boolean {
	if (typeof p === "string") return f === p;
	return (p as RegExp).test(f);
}

function matchSegments(file: string[], pattern: Part[], fileIndex: number, patternIndex: number): boolean {
	let fi = fileIndex;
	let pi = patternIndex;
	const fl = file.length;
	const pl = pattern.length;
	for (; fi < fl && pi < pl; fi++, pi++) {
		const p = pattern[pi];
		if (p === false || p === GLOBSTAR) return false;
		if (!testPart(p, file[fi])) return false;
	}
	if (fi === fl && pi === pl) return true;
	if (fi === fl) return false;
	return fi === fl - 1 && file[fi] === "";
}

type BodySegment = [Part[], number];

function matchGlobStarBodySections(file: string[], bodySegments: BodySegment[], fileIndex: number, bodyIndex: number, globStarDepth: number, sawTail: boolean): boolean | null {
	const bs = bodySegments[bodyIndex];
	if (!bs) {
		for (let i = fileIndex; i < file.length; i++) {
			sawTail = true;
			if (isDotLike(file[i])) return false;
		}
		return sawTail;
	}
	const body = bs[0];
	const after = bs[1];
	while (fileIndex <= after) {
		const m = matchSegments(file.slice(0, fileIndex + body.length), body, fileIndex, 0);
		if (m && globStarDepth < 200) {
			const sub = matchGlobStarBodySections(file, bodySegments, fileIndex + body.length, bodyIndex + 1, globStarDepth + 1, sawTail);
			if (sub !== false) return sub;
		}
		if (isDotLike(file[fileIndex])) return false;
		fileIndex++;
	}
	return null;
}

function matchGlobstar(file: string[], pattern: Part[], fileIndex: number, patternIndex: number): boolean {
	const firstgs = pattern.indexOf(GLOBSTAR, patternIndex);
	const lastgs = pattern.lastIndexOf(GLOBSTAR);
	const head = pattern.slice(patternIndex, firstgs);
	const body = pattern.slice(firstgs + 1, lastgs);
	const tail = pattern.slice(lastgs + 1);
	if (head.length) {
		if (!matchSegments(file.slice(fileIndex, fileIndex + head.length), head, 0, 0)) return false;
		fileIndex += head.length;
	}
	let fileTailMatch = 0;
	if (tail.length) {
		if (tail.length + fileIndex > file.length) return false;
		let tailStart = file.length - tail.length;
		if (matchSegments(file, tail, tailStart, 0)) {
			fileTailMatch = tail.length;
		} else {
			if (file[file.length - 1] !== "" || fileIndex + tail.length === file.length) return false;
			tailStart--;
			if (!matchSegments(file, tail, tailStart, 0)) return false;
			fileTailMatch = tail.length + 1;
		}
	}
	if (!body.length) {
		let sawSome = !!fileTailMatch;
		for (let i = fileIndex; i < file.length - fileTailMatch; i++) {
			sawSome = true;
			if (isDotLike(String(file[i]))) return false;
		}
		return sawSome;
	}
	const bodySegments: BodySegment[] = [[[], 0]];
	let currentBody = bodySegments[0];
	let nonGsParts = 0;
	const nonGsPartsSums = [0];
	for (const b of body) {
		if (b === GLOBSTAR) {
			nonGsPartsSums.push(nonGsParts);
			currentBody = [[], 0];
			bodySegments.push(currentBody);
		} else {
			currentBody[0].push(b);
			nonGsParts++;
		}
	}
	let i = bodySegments.length - 1;
	const fileLength = file.length - fileTailMatch;
	for (const b of bodySegments) b[1] = fileLength - (nonGsPartsSums[i--] + b[0].length);
	return !!matchGlobStarBodySections(file, bodySegments, fileIndex, 0, 0, !!fileTailMatch);
}

function matchOne(file: string[], pattern: Part[], windows: boolean): boolean {
	let fileStartIndex = 0;
	let patternStartIndex = 0;
	if (windows) {
		const fileDrive = typeof file[0] === "string" && /^[a-z]:$/i.test(file[0]);
		const fileUNC = !fileDrive && file[0] === "" && file[1] === "" && file[2] === "?" && /^[a-z]:$/i.test(file[3]);
		const p0 = pattern[0];
		const p3 = pattern[3];
		const patternDrive = typeof p0 === "string" && /^[a-z]:$/i.test(p0);
		const patternUNC = !patternDrive && p0 === "" && pattern[1] === "" && pattern[2] === "?" && typeof p3 === "string" && /^[a-z]:$/i.test(p3);
		const fdi = fileUNC ? 3 : fileDrive ? 0 : -1;
		const pdi = patternUNC ? 3 : patternDrive ? 0 : -1;
		if (fdi !== -1 && pdi !== -1) {
			const fd = file[fdi];
			const pd = pattern[pdi] as string;
			if (fd.toLowerCase() === pd.toLowerCase()) {
				pattern[pdi] = fd;
				patternStartIndex = pdi;
				fileStartIndex = fdi;
			}
		}
	}
	file = levelTwoFileOptimize(file, windows);
	if (pattern.includes(GLOBSTAR)) return matchGlobstar(file, pattern, fileStartIndex, patternStartIndex);
	return matchSegments(file, pattern, fileStartIndex, patternStartIndex);
}

const globMagic = /[?*]|[+@!]\(.*?\)|\[|\]/;

export function compileGlob(pattern: string, windows = isWindows, nocase = isMacOS || isWindows): GlobPattern[] {
	pattern = pattern.replace(/\\/g, "/");
	const globSet: string[] = [];
	const expanded = /\{(?:(?!\{).)*\}/.test(pattern) ? braceExpandAll(pattern) : [pattern];
	for (const g of expanded) if (!globSet.includes(g)) globSet.push(g);
	const globParts = secondPhasePreProcess(firstPhasePreProcess(globSet.map((s) => slashSplit(s, windows))));
	const windowsNoMagicRoot = windows && nocase;
	const set: Part[][] = [];
	for (const s of globParts) {
		let parsed: Part[];
		const isUNC = windowsNoMagicRoot && s[0] === "" && s[1] === "" && (s[2] === "?" || !globMagic.test(s[2])) && !globMagic.test(s[3] ?? "");
		const isDrive = windowsNoMagicRoot && /^[a-z]:/i.test(s[0]);
		if (isUNC) parsed = [...s.slice(0, 4), ...s.slice(4).map((ss) => parsePart(ss, nocase))];
		else if (isDrive) parsed = [s[0], ...s.slice(1).map((ss) => parsePart(ss, nocase))];
		else parsed = s.map((ss) => parsePart(ss, nocase));
		if (parsed.indexOf(false) === -1) set.push(parsed);
	}
	if (windows) {
		for (let i = 0; i < set.length; i++) {
			const p = set[i];
			const p3 = p[3];
			if (p[0] === "" && p[1] === "" && globParts[i][2] === "?" && typeof p3 === "string" && /^[a-z]:$/i.test(p3)) p[2] = "?";
		}
	}
	return set;
}

/** Match a candidate against previously compiled alternatives (including globstar sections). */
export function matchCompiledGlob(path: string, patterns: GlobPattern[], windows = isWindows): boolean {
	const ff = slashSplit(windows ? path.split("\\").join("/") : path, windows);
	for (const compiled of patterns) {
		if (matchOne(ff.slice(), compiled.slice(), windows)) return true;
	}
	return false;
}

/** Node's `matchGlobPattern(path, pattern, windows)`. */
export function matchGlobPattern(path: unknown, pattern: unknown, windows = isWindows): boolean {
	validateString(path, "path");
	validateString(pattern, "pattern");
	if (!pattern) return path === "";
	return matchCompiledGlob(path, compileGlob(pattern, windows), windows);
}

export default { matchGlobPattern };
