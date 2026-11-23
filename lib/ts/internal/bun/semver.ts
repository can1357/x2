// Bun 1.4.4: src/semver/{Version,SemverQuery,SemverRange}.rs and src/semver_jsc/SemverObject.rs.
// order() accepts partial versions (missing fields take their maximum); satisfies() needs a
// complete candidate and reads its range with Bun's deliberately permissive npm range parser.
const MAX = 18446744073709551615n;
type Version = [bigint, bigint, bigint, string];
interface Parsed {
	parts: (bigint | undefined)[];
	pre: string;
	wild: number; // index of first wildcard/missing component; 3 for a full version
	end: number;
	valid: boolean;
	overflow: boolean;
}

const digit = (c: number) => c >= 48 && c <= 57;
const alpha = (c: number) => (c >= 65 && c <= 90) || (c >= 97 && c <= 122);
const space = (c: number) => c === 32 || (c >= 9 && c <= 13);
const wildcard = (c: number) => c === 120 || c === 88 || c === 42;
function uint(s: string, i: number, end: number): bigint | undefined {
	while (i < end && s.charCodeAt(i) === 48) i++;
	if (end === i) return 0n;
	if (end - i > 20) return undefined;
	const n = BigInt(s.slice(i, end));
	return n <= MAX ? n : undefined;
}

function parse(s: string, start: number): Parsed {
	const p: Parsed = { parts: [], pre: "", wild: 3, end: start, valid: true, overflow: false };
	let i = start;
	if (i === s.length) { p.valid = false; return p; }
	while (i < s.length && (space(s.charCodeAt(i)) || s[i] === "v" || s[i] === "=")) i++;
	let part = 0;
	while (i < s.length) {
		const c = s.charCodeAt(i);
		if (digit(c)) {
			const begin = i++;
			while (digit(s.charCodeAt(i))) i++;
			if (part < 3) {
				const n = uint(s, begin, i);
				if (n === undefined) {
					p.valid = false;
					if (p.wild === 3) { p.overflow = true; break; }
				}
				p.parts[part++] = n;
			}
			if (part !== 3 && s[i] === ".") i++;
		} else if (wildcard(c)) {
			if (i > start && digit(s.charCodeAt(i - 1))) p.valid = false;
			do { i++; } while (wildcard(s.charCodeAt(i)));
			if (s[i] === ".") i++;
			if (p.wild === 3 && part < 3) p.wild = part++;
		} else if (c === 32) {
			break;
		} else if ("|^#&%!".includes(s[i])) {
			i = Math.max(start, i - 1); // SemverQuery will advance over the delimiter.
			break;
		} else if (c === 45 || c === 43 || (p.wild === 3 && part >= 2 && alpha(c))) {
			if (p.wild === 3 && part < (c === 45 ? 2 : 1)) { p.valid = false; break; }
			// An initial letter is Bun's implicit prerelease (1.0.0rc1). A '-' inside
			// a build is never a prerelease separator, including in +build-2.
			const implicit = alpha(c);
			let state = 0;
			const begin = i;
			let tagStart = i;
			while (i < s.length) {
				const t = s.charCodeAt(i);
				if (t === 43) {
					if (state === 1 || (state === 0 && implicit)) p.pre = s.slice(tagStart, i);
					state = 2;
				} else if (t === 45) {
					if (state === 0) { state = 1; tagStart = i + 1; }
				} else if (!alpha(t) && !digit(t) && t !== 46) break;
				i++;
			}
			if (state === 1) p.pre = s.slice(tagStart, i);
			if (implicit && (state === 0 || i < s.length)) p.pre = s.slice(begin, i);
			break;
		} else {
			p.valid = false;
			break;
		}
	}
	if (p.wild === 3) {
		if (part === 0) p.valid = false;
		p.wild = part;
	}
	p.end = i;
	return p;
}

function filled(p: Parsed, fill: bigint): Version {
	return [p.parts[0] ?? fill, p.parts[1] ?? fill, p.parts[2] ?? fill, p.pre];
}
function cmp<T extends bigint | number | string>(a: T, b: T): number { return a < b ? -1 : a > b ? 1 : 0; }
function core(a: Version, b: Version): number { return cmp(a[0], b[0]) || cmp(a[1], b[1]) || cmp(a[2], b[2]); }
function identifier(s: string): bigint | undefined {
	if (!s.length) return undefined;
	for (let i = 0; i < s.length; i++) if (!digit(s.charCodeAt(i))) return undefined;
	return uint(s, 0, s.length);
}
function compare(a: Version, b: Version): number {
	const n = core(a, b);
	if (n || a[3] === b[3]) return n;
	if (!a[3] || !b[3]) return a[3] ? -1 : 1;
	const x = a[3].split("."), y = b[3].split(".");
	for (let i = 0; i < x.length && i < y.length; i++) {
		if (x[i] === y[i]) continue;
		const p = identifier(x[i]), q = identifier(y[i]);
		const d = p === undefined ? (q === undefined ? cmp(x[i], y[i]) : 1) : (q === undefined ? -1 : cmp(p, q));
		if (d) return d;
	}
	return cmp(x.length, y.length);
}

type Op = "=" | ">=" | ">" | "<=" | "<";
type Bound = [Op, Version];
const ZERO: Version = [0n, 0n, 0n, ""];
const NONE: Bound = ["<", [0n, 0n, 0n, "0"]];
// Desugar an inclusive bucket (1.x, ~1.2, ^0.0.3, ...) to its exclusive ceiling.
function next(v: Version, field: number, lower: boolean): Bound {
	if (v[field] === MAX && lower) return field === 0 ? NONE : next(v, field - 1, true);
	const ceiling = v[field] === MAX;
	const b: Version = [v[0], v[1], v[2], lower || ceiling ? "" : "0"];
	if (!ceiling) b[field] = (v[field] as bigint) + 1n;
	for (let i = field + 1; i < 3; i++) b[i] = ceiling ? MAX : 0n;
	return [lower ? ">=" : ceiling ? "<=" : "<", b];
}

// Fold Bun's OR-of-ANDs while scanning: a large range need not allocate a query tree.
class Group {
	private any = false;
	private valid = true;
	private pre = false;
	private count = 0;
	private alternatives = false;
	private exactPre = "";
	private exact = false;
	private v: Version;
	constructor(candidate: Version) { this.v = candidate; }
	or(): void {
		if (!this.count && !this.alternatives) return;
		this.any ||= this.valid && (!this.v[3] || this.pre);
		this.alternatives = true;
		this.count = 0;
		this.valid = true;
		this.pre = false;
	}
	bound(op: Op, b: Version): void {
		this.count++;
		this.exact = op === "=";
		this.exactPre = b[3];
		const d = compare(this.v, b);
		if (b[3] && this.v[3] && !core(this.v, b)) this.pre = true;
		this.valid &&= op === "=" ? d === 0 : op === "<" ? d < 0 : op === ">" ? d > 0 : op === "<=" ? d <= 0 : d >= 0 || (!core(b, ZERO) && !b[3]);
	}
	finish(): boolean {
		// Bun's exact-version fast path compares the prerelease bytes, not its numeric identifiers.
		if (!this.alternatives && this.count === 1 && this.exact) return this.valid && this.v[3] === this.exactPre;
		return this.any || (this.valid && (!this.v[3] || this.pre));
	}
}
function addNext(g: Group, v: Version, field: number, lower = false): void {
	const b = next(v, field, lower);
	g.bound(b[0], b[1]);
}
function add(g: Group, op: string, p: Parsed): void {
	const v = filled(p, 0n), w = p.wild;
	if (op === "^" || op === "~") {
		if (p.parts[0] === undefined) { if (p.valid) g.bound(">=", ZERO); return; }
		const minor = p.parts[1] !== undefined, patch = p.parts[2] !== undefined;
		if (!minor) v[2] = 0n;
		if (!minor || !patch) v[3] = "";
		g.bound(">=", v);
		addNext(g, v, !minor ? 0 : op === "~" ? 1 : v[0] !== 0n ? 0 : v[1] !== 0n || !patch ? 1 : 2);
	} else if (w === 3) {
		g.bound(op as Op, v);
	} else if (w === 0) {
		if ((op === ">" || op === "<") && p.valid) g.bound(NONE[0], NONE[1]);
		else g.bound(">=", ZERO);
	} else if (op === ">" || op === "<=") {
		addNext(g, v, w - 1, op === ">");
	} else {
		v[2] = 0n;
		if (w === 1) v[1] = 0n;
		v[3] = op === "<" ? "0" : "";
		g.bound(op === "<" ? "<" : ">=", v);
		if (op === "=") addNext(g, v, w - 1);
	}
}

function inRange(candidate: Version, s: string): boolean {
	const g = new Group(candidate);
	let i = 0, op = "", or = false, after = false;
	while (i < s.length) {
		const c = s[i];
		let bare = false;
		if (c === ">" || c === "<") {
			i++;
			while (s[i] === " ") i++;
			op = c;
			if (s[i] === "=") { op += "="; i++; }
		} else if (c === "=" || c === "v") { i++; op = "="; bare = true; }
		else if (c === "^" || c === "~") { i++; op = c; if (c === "~" && s[i] === ">") i++; }
		else if (digit(s.charCodeAt(i)) || wildcard(s.charCodeAt(i))) { op = "="; bare = true; }
		else if (c === "|") { while (s[i] === "|") i++; or = true; op = ""; continue; }
		else if (c === "-") i++;
		else if (c === " ") { i++; continue; }
		else {
			do { i++; } while (i < s.length && s[i] !== " " && s[i] !== "|");
			op = ""; after = false;
			continue;
		}
		while (s[i] === " ") i++;
		const p = parse(s, i);
		if (p.overflow) return false;
		i = p.end;
		let hi: Parsed | undefined;
		if (s[i] === " " || s[i] === "-") {
			let j = i;
			while (space(s.charCodeAt(j))) j++;
			if (s[j] === "-") {
				j++;
				while (space(s.charCodeAt(j))) j++;
				if (s[j] === "v" || s[j] === "=") j++;
				while (space(s.charCodeAt(j))) j++;
				if (digit(s.charCodeAt(j)) || wildcard(s.charCodeAt(j))) hi = parse(s, j);
			}
		}
		const valid = p.valid && hi === undefined;
		if (bare && !(after && valid)) or = true;
		after = valid && s[i] === " ";
		i = (hi === undefined ? p.end : hi.end) + 1;
		if (!hi && !op) continue;
		if (or) g.or();
		or = false;
		if (hi) {
			if (hi.overflow) return false;
			g.bound(">=", filled(p, 0n));
			if (hi.wild === 3) g.bound("<=", filled(hi, 0n));
			else if (hi.wild) addNext(g, filled(hi, 0n), hi.wild - 1);
		} else add(g, op, p);
	}
	return g.finish();
}

function text(value: unknown): string {
	if (typeof value === "symbol") throw new TypeError("Cannot convert a symbol to a string");
	return String(value);
}
const nonAscii = /[^\x00-\x7f]/;
export const semver = {
	satisfies(version: unknown, range: unknown): boolean {
		const input = text(version), r = text(range);
		if (nonAscii.test(input) || nonAscii.test(r)) return false;
		const v = input.trim();
		const p = parse(v, 0);
		return p.valid && p.wild === 3 && p.end === v.length && inRange(filled(p, 0n), r);
	},
	order(left: unknown, right: unknown): number {
		const l = text(left), r = text(right);
		if (nonAscii.test(l) || nonAscii.test(r)) return 0;
		const a = parse(l, 0);
		if (!a.valid) throw new Error(`Invalid SemVer: ${l}\n`);
		if (l === r) return 0;
		const b = parse(r, 0);
		if (!b.valid) throw new Error(`Invalid SemVer: ${r}\n`);
		return compare(filled(a, MAX), filled(b, MAX));
	},
};
