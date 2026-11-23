import { loadDocuments } from "internal:bun/yaml-parser";

// Bun resolves only *plain* scalars. Quoted strings, dates and non-core tags stay strings.
function resolvePlain(text: string, tag: string | null): unknown {
	if (tag === null || tag === "!!null") {
		if (text === "~" || text === "null" || text === "Null" || text === "NULL") return null;
	}
	if (tag === null || tag === "!!bool") {
		if (text === "true" || text === "True" || text === "TRUE") return true;
		if (text === "false" || text === "False" || text === "FALSE") return false;
	}
	if (tag === null || tag === "!!int" || tag === "!!float") {
		if (/^[+-]?(?:[0-9]+(?:\.[0-9]*)?|\.[0-9]+)(?:[eE][+-]?[0-9]+)?$/.test(text)) return Number(text);
		if (/^[+-]?0(?:x[0-9a-fA-F]+|o[0-7]+)$/.test(text)) {
			return text[0] === "-" ? -Number(text.slice(1)) : Number(text[0] === "+" ? text.slice(1) : text);
		}
		if (/^[+-]?\.(?:inf|Inf|INF)$/.test(text)) return text[0] === "-" ? -Infinity : Infinity;
		if (/^\.(?:nan|NaN|NAN)$/.test(text)) return NaN;
	}
	return text;
}

function parse(input: unknown): unknown {
	let text: string;
	if (ArrayBuffer.isView(input) || input instanceof ArrayBuffer ||
		(typeof SharedArrayBuffer !== "undefined" && input instanceof SharedArrayBuffer)) {
		text = new TextDecoder().decode(input);
	} else {
		if (typeof input === "symbol") throw new TypeError("Cannot convert a symbol to a string");
		text = String(input);
	}
	const docs = loadDocuments(text, resolvePlain);
	return docs.length > 1 ? docs : docs.length ? docs[0] : null;
}

const ambiguous = /^(?:true|True|TRUE|false|False|FALSE|yes|Yes|YES|no|No|NO|on|On|ON|off|Off|OFF|n|N|y|Y|null|Null|NULL|~|\.(?:inf|Inf|INF|nan|NaN|NAN))$/;
const indicators = /^[&*?|\-<>!%@:,\[\]{}#'"` \ufeff]|[ :\t\r\n]$|[\[\]{},#`'"\x00-\x1f\x7f\x85\xa0\u2028\u2029]|:[ \t\n\r]|(?:---|\.\.\.)(?:[ \n\t\r]|$)/;
// Bun conservatively quotes some near-numbers ("1e", ".") too.
function looksNumeric(s: string): boolean {
	if (!/^[0-9.+-]/.test(s)) return false;
	let i = s[0] === "+" || s[0] === "-" ? 1 : 0;
	if (i === s.length) return false;
	if (i && /^\.(?:inf|Inf|INF)/.test(s.slice(i))) return true;
	let base = 10;
	if (s[i] === "0" && /[XxOo]/.test(s[i + 1] || " ")) {
		base = s[i + 1].toLowerCase() === "x" ? 16 : 8;
		i += 2;
		if (i === s.length) return false;
	}
	let dot = false, exponent = false, minus = false;
	for (; i < s.length; i++) {
		const c = s[i];
		if (c >= "0" && c <= "9") continue;
		if (base === 16 && /[a-fA-F]/.test(c)) continue;
		if (base === 10 && !exponent && (c === "e" || c === "E")) { exponent = true; continue; }
		if (base === 10 && !dot && c === ".") { dot = true; continue; }
		if (base !== 16 && c === "+") continue;
		if (!minus && c === "-") { minus = true; continue; }
		return false;
	}
	return true;
}
const escapes: Record<string, string> = {
	"\0": "0", "\x07": "a", "\b": "b", "\t": "t", "\n": "n", "\v": "v", "\f": "f", "\r": "r", "\x1b": "e",
	'"': '"', "\\": "\\", "\x85": "N", "\xa0": "_", "\u2028": "L", "\u2029": "P",
};
function stringToken(s: string): string {
	if (s && !indicators.test(s) && !ambiguous.test(s) && !looksNumeric(s)) return s;
	return '"' + s.replace(/["\\\x00-\x1f\x7f\x85\xa0\u2028\u2029]/g, ch =>
		"\\" + (escapes[ch] || "x" + ch.charCodeAt(0).toString(16).padStart(2, "0"))) + '"';
}

function unbox(value: unknown): unknown {
	if (value instanceof Number) return Number.prototype.valueOf.call(value);
	if (value instanceof Boolean) return Boolean.prototype.valueOf.call(value);
	if (value instanceof String) return String.prototype.valueOf.call(value);
	if (typeof BigInt === "function" && value instanceof BigInt) return BigInt.prototype.valueOf.call(value);
	return value;
}
function omitted(value: unknown): boolean {
	return value === undefined || typeof value === "symbol" || typeof value === "function";
}

type Ref = { key: string | null; item: boolean; anchor?: string; emitted?: boolean };

function stringify(value: unknown, replacer?: unknown, space?: unknown): string | undefined {
	if (omitted(value)) return undefined;
	if (replacer != null) throw new Error("YAML.stringify does not support the replacer argument");
	space = unbox(space);
	const indent = typeof space === "string" ? space.slice(0, 10) :
		typeof space === "number" && space >= 1 ? " ".repeat(Math.min(10, Math.trunc(space))) : "";
	const refs = new Map<object, Ref>();
	const counters = new Map<string, number>();
	counters.set("root", 1);
	let items = 0;

	// Assign names only to shared nodes, in order of the *second* visit. The
	// first occurrence determines whether a name comes from a key or array item.
	function visit(raw: unknown, key: string | null, item: boolean): void {
		const v = unbox(raw);
		if (typeof v === "bigint") throw new Error("YAML.stringify cannot serialize BigInt");
		if (v === null || typeof v !== "object") return;
		const ref = refs.get(v);
		if (ref) {
			if (ref.anchor !== undefined) return;
			if (ref.item) ref.anchor = "item" + items++;
			else if (ref.key === null) ref.anchor = "root";
			else {
				const safe = /^[A-Za-z0-9._-]+$/.test(ref.key) && !/^(?:item|root|value)[0-9]+$/.test(ref.key);
				const stem = safe ? ref.key : "value";
				const n = counters.get(stem) || 0;
				ref.anchor = stem + (!safe || n ? String(n) : "");
				counters.set(stem, n + 1);
			}
			return;
		}
		refs.set(v, { key, item });
		if (Array.isArray(v)) { for (const child of v) visit(child, null, true); }
		else {
			const map = v as Record<string, unknown>;
			for (const k in map) if (Object.hasOwn(map, k)) visit(map[k], k, false);
		}
	}
	visit(value, null, false);

	const out: string[] = [];
	function emit(raw: unknown, depth: number, offset: number, afterKey: boolean): void {
		const v = unbox(raw);
		if (v === null || typeof v !== "object") {
			if (afterKey) out.push(" ");
			if (typeof v === "bigint") throw new Error("YAML.stringify cannot serialize BigInt");
			out.push(typeof v === "string" ? stringToken(v) : v === Infinity ? ".inf" : v === -Infinity ? "-.inf" :
				Number.isNaN(v) ? ".nan" : Object.is(v, -0) ? "-0" : String(v));
			return;
		}
		const line = () => out.push("\n", indent.repeat(depth), " ".repeat(offset));
		const ref = refs.get(v);
		if (ref?.anchor !== undefined) {
			if (afterKey) { line(); afterKey = false; }
			out.push(ref.emitted ? "*" : "&", ref.anchor);
			if (ref.emitted) return;
			ref.emitted = true;
			if (indent) line(); else out.push(" ");
		}
		const array = Array.isArray(v);
		if (!indent) out.push(array ? "[" : "{");
		let count = 0;
		function entry(k: string | null, child: unknown): void {
			if (omitted(child)) return;
			if (indent && (count || afterKey)) line();
			else if (!indent && count) out.push(",");
			count++;
			if (k === null) {
				if (indent) out.push("- ");
				emit(child, depth, offset + 2, false);
			} else {
				out.push(stringToken(k), indent ? ":" : ": ");
				emit(child, depth + 1, offset, !!indent);
			}
		}
		if (array) { for (const child of v) entry(null, child); }
		else {
			const map = v as Record<string, unknown>;
			for (const k in map) if (Object.hasOwn(map, k)) entry(k, map[k]);
		}
		if (!indent) out.push(array ? "]" : "}");
		else if (!count) { if (afterKey) out.push(" "); out.push(array ? "[]" : "{}"); }
	}
	emit(value, 0, 0, false);
	return out.join("");
}

export const YAML = { parse, stringify };
