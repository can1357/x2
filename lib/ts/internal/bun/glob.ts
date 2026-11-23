// Bun.Glob: unlike path.matchesGlob, matching is case-sensitive, includes leading dots,
// treats backslash as an escape and permits whole-pattern negation. Scans test path
// components and apply dot/symlink policy while walking, not after collecting a tree.
import { promises, readdirSync, statSync } from "node:fs";
import { resolve } from "node:path";
import { invalidArguments, systemError } from "internal:bun/errors";

// biome-ignore lint/suspicious/noExplicitAny: the FS driver returns either Stats or Dirent[].
type Dynamic = any;

type Token =
	| { kind: "text"; text: string }
	| { kind: "one" | "star" | "starPlus" | "tree" | "dirs" }
	| { kind: "class"; re: RegExp }
	| { kind: "group"; op: string; branches: Token[][] }
	| { kind: "range"; first: number; last: number; step: number; width: number; letters: boolean };

function escaped(c: string): string {
	return c === "n" ? "\n" : c === "t" ? "\t" : c === "r" ? "\r" : c;
}

function classEnd(s: string, i: number): number {
	for (let j = i + 1; j < s.length; j++) {
		if (s[j] === "\\") j++;
		else if (s[j] === "]") return j;
	}
	return -1;
}

// Split on separators belonging to this group, not escaped or nested ones.
function groupParts(s: string, open: number): { parts: string[]; end: number } | undefined {
	const parts: string[] = [];
	const closes = [s[open] === "{" ? "}" : ")"];
	const separator = s[open] === "{" ? "," : "|";
	let start = open + 1;
	for (let j = start; j < s.length; j++) {
		const c = s[j];
		if (c === "\\") j++;
		else if (c === "[") {
			const end = classEnd(s, j);
			if (end !== -1) j = end;
		} else if (c === "{" || (c === "(" && "@+?!*".includes(s[j - 1]))) {
			closes.push(c === "{" ? "}" : ")");
		} else if (c === closes[closes.length - 1]) {
			closes.pop();
			if (!closes.length) {
				parts.push(s.slice(start, j));
				return { parts, end: j };
			}
		} else if (c === separator && closes.length === 1) {
			parts.push(s.slice(start, j));
			start = j + 1;
		}
	}
	return undefined;
}

function rangeToken(body: string): Token | undefined {
	const m = /^(-?\d+|[a-zA-Z])\.\.(-?\d+|[a-zA-Z])(?:\.\.(-?\d+))?$/.exec(body);
	if (!m) return undefined;
	const letters = /^[a-zA-Z]$/.test(m[1]);
	if (letters !== /^[a-zA-Z]$/.test(m[2])) return undefined;
	return { kind: "range", letters, first: letters ? m[1].charCodeAt(0) : Number(m[1]),
		last: letters ? m[2].charCodeAt(0) : Number(m[2]), step: Math.abs(Number(m[3])) || 1,
		width: /^-?0\d/.test(m[1]) || /^-?0\d/.test(m[2]) ? Math.max(m[1].length, m[2].length) : 0 };
}

function compile(s: string): Token[] {
	const tokens: Token[] = [];
	let text = "";
	for (let i = 0; i < s.length; i++) {
		const c = s[i];
		let token: Token | undefined;
		if (c === "{" || ("@?!+*".includes(c) && s[i + 1] === "(")) {
			const group = groupParts(s, c === "{" ? i : i + 1);
			if (group) {
				if (c === "{" && group.parts.length === 1) token = rangeToken(group.parts[0]);
				if (!token) token = { kind: "group", op: c, branches: group.parts.map(compile) };
				i = group.end;
			}
		}
		if (!token && c === "*") {
			const start = i;
			while (s[i + 1] === "*") i++;
			const tree = i === start + 1 && (start === 0 || s[start - 1] === "/");
			if (tree && s[i + 1] === "/") { token = { kind: "dirs" }; i++; }
			else if (tree && i + 1 === s.length) token = { kind: "tree" };
			else token = { kind: start + 1 === s.length && s.slice(0, start).endsWith("**/") ? "starPlus" : "star" };
		} else if (!token && c === "?") token = { kind: "one" };
		else if (!token && c === "[") {
			const end = classEnd(s, i);
			if (end > i + 1) {
				let body = s.slice(i + 1, end);
				if (body[0] === "!") body = `^${body.slice(1)}`;
				let re: RegExp;
				try { re = new RegExp(`[${body}]`, "u"); } catch { re = /(?!)/; }
				token = { kind: "class", re };
				i = end;
			}
		}
		if (token) {
			if (text) { tokens.push({ kind: "text", text }); text = ""; }
			tokens.push(token);
		} else text += c === "\\" && i + 1 < s.length ? escaped(s[++i]) : c;
	}
	if (text) tokens.push({ kind: "text", text });
	return tokens;
}

function nextChar(s: string, i: number): number {
	return i + ((s.codePointAt(i) as number) > 65535 ? 2 : 1);
}

// Track reachable input offsets instead of backtracking through combinations of stars
// and alternatives. Numeric ranges consume digits directly, even for {1..1000000000}.
function ends(s: string, start: number, tokens: Token[]): Set<number> {
	let positions = new Set([start]);
	for (const t of tokens) {
		const next = new Set<number>();
		for (const p of positions) {
			if (t.kind === "text") {
				if (s.startsWith(t.text, p)) next.add(p + t.text.length);
			} else if (t.kind === "one" || t.kind === "class") {
				if (p < s.length) {
					const end = nextChar(s, p);
					if (t.kind === "one" ? s[p] !== "/" : t.re.test(s.slice(p, end))) next.add(end);
				}
			} else if (t.kind === "range") {
				const min = Math.min(t.first, t.last), max = Math.max(t.first, t.last);
				if (t.letters) {
					const n = s.charCodeAt(p);
					if (n >= min && n <= max && (n - t.first) % t.step === 0) next.add(p + 1);
				} else {
					const digits = s[p] === "-" ? p + 1 : p;
					let n = 0;
					for (let j = digits; j < s.length; j++) {
						const d = s.charCodeAt(j) - 48;
						if (d < 0 || d > 9 || (j > digits && !t.width && s[digits] === "0")) break;
						n = n * 10 + d;
						const value = p === digits ? n : -n;
						if ((!t.width || j - p + 1 === t.width) && value >= min && value <= max && (value - t.first) % t.step === 0) next.add(j + 1);
					}
				}
			} else if (t.kind === "group") {
				const reached = new Set<number>();
				const pending = [p];
				while (pending.length) {
					const from = pending.pop() as number;
					for (const branch of t.branches) for (const end of ends(s, from, branch)) {
						if (reached.has(end)) continue;
						reached.add(end);
						if ((t.op === "*" || t.op === "+") && end > from) pending.push(end);
					}
				}
				if (t.op === "!") {
					for (let j = p;; j = nextChar(s, j)) {
						if (!reached.has(j)) next.add(j);
						if (j === s.length || s[j] === "/") break;
					}
				} else {
					if (t.op === "*" || t.op === "?") next.add(p);
					for (const end of reached) next.add(end);
				}
			} else {
				if (t.kind !== "starPlus") next.add(p);
				for (let j = p; j < s.length;) {
					const slash = s[j] === "/";
					if ((t.kind === "star" || t.kind === "starPlus") && slash) break;
					j = nextChar(s, j);
					if (t.kind !== "dirs" || slash) next.add(j);
				}
			}
		}
		positions = next;
		if (!positions.size) break;
	}
	return positions;
}

class Pattern {
	readonly tokens: Token[];
	readonly negate: boolean;
	constructor(raw: string) {
		let i = 0;
		while (raw[i] === "!" && raw[i + 1] !== "(") i++;
		this.negate = i % 2 === 1;
		this.tokens = compile(raw.slice(i));
	}
	matches(s: string): boolean {
		const t = this.tokens;
		let ok: boolean;
		if (!t.length) ok = s.length === 0;
		else if (t.length === 1 && t[0].kind === "text") ok = s === t[0].text;
		else if (t.length === 1 && t[0].kind === "star") ok = !s.includes("/");
		else if (t.length === 2 && t[0].kind === "star" && t[1].kind === "text") ok = s.endsWith(t[1].text) && !s.slice(0, s.length - t[1].text.length).includes("/");
		else ok = ends(s, 0, t).has(s.length);
		return this.negate !== ok;
	}
}

interface ScanOptions {
	cwd?: string;
	dot?: boolean;
	absolute?: boolean;
	onlyFiles?: boolean;
	followSymlinks?: boolean;
	throwErrorOnBrokenSymlink?: boolean;
}

function scanOptions(input?: string | ScanOptions): ScanOptions {
	if (input == null) return {};
	if (typeof input === "string") return { cwd: input };
	if (typeof input !== "object" && typeof input !== "function") throw invalidArguments("GlobScanOptions must be an object");
	if (input.cwd != null && typeof input.cwd !== "string") throw invalidArguments("GlobScanOptions.cwd must be a string");
	return input;
}

interface Component {
	raw: string;
	literal: boolean;
	pattern: Pattern;
}

interface WalkState {
	path: string;
	index: number;
	// Only followed links participate in cycle detection. A sibling alias still has
	// its own results, even when it resolves to a previously visited directory.
	links: string[];
}

interface Request {
	op: "stat" | "read";
	path: string;
	// Missing static path prefixes are ordinary non-matches; a missing cwd is not.
	optional?: boolean;
	shown: string;
}

function append(dir: string, name: string): string {
	return dir === "" ? name : dir.endsWith("/") ? dir + name : `${dir}/${name}`;
}

function* walk(raw: string, parts: Component[], options: ScanOptions): Generator<Request, Set<string>, Dynamic> {
	const cwd = resolve(options.cwd || ".");
	const files = options.onlyFiles == null || !!options.onlyFiles;
	const absolute = raw.startsWith("/") || !!options.absolute;
	const result = new Set<string>();
	const root = yield { op: "stat", path: cwd, shown: options.cwd || "." };
	if (!root.isDirectory()) throw systemError(20, "open", options.cwd || ".");
	if (!parts.length || raw === "." || raw === "..") return result;
	const pending: WalkState[] = [{ path: raw.startsWith("/") ? "/" : "", index: 0, links: [] }];
	const seen = new Set<string>();
	const trailing = raw.endsWith("/");
	while (pending.length) {
		const state = pending.pop() as WalkState;
		let index = state.index, path = state.path;
		// Literal path portions use a direct stat, including literal symlinks. This
		// avoids reading entire directories for an exact filename or static prefix.
		while (index < parts.length && parts[index].literal) path = append(path, parts[index++].raw);
		const dir = path.startsWith("/") ? path : append(cwd, path);
		if (index === parts.length) {
			const st = yield { op: "stat", path: dir, shown: path, optional: true };
			if (st && (!files || st.isFile())) result.add(absolute ? resolve(dir) : path);
			continue;
		}
		const key = `${index}:${path}`;
		if (seen.has(key)) continue;
		seen.add(key);
		const entries = yield { op: "read", path: dir, shown: path, optional: path !== "" };
		if (!entries) continue;
		const recursive = parts[index].raw === "**";
		let test = index;
		while (test < parts.length - 1 && parts[test].raw === "**") test++;
		const part = parts[test], last = test === parts.length - 1;
		// With a trailing slash, a final isolated ** enumerates directories at this
		// level; **/*/ instead visits entries throughout the tree (Bun 1.4.4).
		const descend = recursive && !(trailing && part.raw === "**" && last);
		for (const entry of entries) {
			const name: string = entry.name;
			const visible = options.dot || !name.startsWith(".");
			const matches = (visible || part.raw.startsWith(".")) && part.pattern.matches(name);
			const recurse = descend && visible;
			if (!matches && !recurse) continue;
			const child = append(path, name);
			const disk = append(dir, name);
			let isDir = entry.isDirectory(), isFile = entry.isFile(), links = state.links;
			let cycle = false;
			if (entry.isSymbolicLink() && options.followSymlinks) {
				const st = yield { op: "stat", path: disk, shown: child, optional: !options.throwErrorOnBrokenSymlink };
				if (st) {
					isDir = st.isDirectory();
					isFile = st.isFile();
					if (isDir) {
						const id = `${st.dev}:${st.ino}`;
						cycle = links.includes(id);
						if (!cycle) links = [...links, id];
					}
				}
			}
			if (matches && last && (!files || isFile) && (!trailing || (recursive && part.raw !== "**") || isDir)) {
				result.add(absolute ? resolve(disk) : child);
			}
			if (isDir && !cycle) {
				if (recurse) pending.push({ path: child, index, links });
				if (matches && !last) pending.push({ path: child, index: test + 1, links });
			}
		}
	}
	return result;
}

function onFsError(req: Request, err: Dynamic): undefined {
	if (req.optional && (err.code === "ENOTDIR" || err.code === "ENOENT" || err.code === "ELOOP")) return undefined;
	if (typeof err.errno === "number") throw systemError(Math.abs(err.errno), "open", req.shown);
	throw err;
}

const dirents = { withFileTypes: true };

function runSync(plan: Generator<Request, Set<string>, Dynamic>): IterableIterator<string> {
	let step = plan.next();
	while (!step.done) {
		const req = step.value;
		let value: Dynamic;
		try { value = req.op === "stat" ? statSync(req.path) : readdirSync(req.path, dirents); }
		catch (e) { value = onFsError(req, e); }
		step = plan.next(value);
	}
	return step.value.values();
}

async function* runAsync(plan: Generator<Request, Set<string>, Dynamic>): AsyncGenerator<string> {
	let step = plan.next();
	while (!step.done) {
		const req = step.value;
		let value: Dynamic;
		try { value = req.op === "stat" ? await promises.stat(req.path) : await promises.readdir(req.path, dirents); }
		catch (e) { value = onFsError(req, e); }
		step = plan.next(value);
	}
	for (const name of step.value) yield name;
}

export class Glob {
	#raw: string;
	#matcher: Pattern;
	#parts: Component[] | undefined;
	constructor(pattern: string) {
		if (typeof pattern !== "string") throw invalidArguments("pattern must be a string");
		this.#raw = pattern;
		this.#matcher = new Pattern(pattern);
	}
	match(str: string): boolean {
		if (typeof str !== "string") throw invalidArguments("str must be a string");
		return this.#matcher.matches(str);
	}
	#plan(input?: string | ScanOptions): Generator<Request, Set<string>, Dynamic> {
		const options = scanOptions(input);
		if (!this.#parts) {
			this.#parts = this.#raw.split("/").filter((s) => s.length > 0).map((raw) => ({
				raw,
				literal: !/[*?[\]{}\\]/.test(raw) && !raw.startsWith("!") && !/[@+]\(/.test(raw),
				pattern: new Pattern(raw),
			}));
		}
		return walk(this.#raw, this.#parts, options);
	}
	scanSync(input?: string | ScanOptions): IterableIterator<string> {
		return runSync(this.#plan(input));
	}
	scan(input?: string | ScanOptions): AsyncGenerator<string> {
		return runAsync(this.#plan(input));
	}
}
