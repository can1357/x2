// Bun.TOML: tomllib owns the TOML grammar and returns x2 dictionaries and lists,
// which already have JavaScript object and array semantics. In the absence of JS
// Temporal, retain its real datetime/date/time values (microsecond precision,
// Python's supported years 1–9999) rather than passing dates off as strings.
import * as py from "py:builtins";
import { blobBytesSync, blobInternal } from "internal:blob";
import { codedError } from "internal:errors";
import { lazyModule } from "internal:pyutil";
import { type Dynamic, isAnyArrayBuffer } from "internal:webstreams/util";

const tomllib: () => Dynamic = lazyModule("tomllib");
const datetime: () => Dynamic = lazyModule("datetime");
const prefix = "TOML Parse error: ";
const intRange = prefix + "Integer is outside the 64-bit signed range";

function inputText(input: unknown): string {
	if (typeof input === "string") return input.toWellFormed();
	if (input == null) throw codedError("ERR_INVALID_ARG_TYPE", "input must be a string, ArrayBuffer, ArrayBufferView or Blob", TypeError);
	if (typeof input === "symbol") throw new TypeError("Cannot convert a symbol to a string");
	const blob = blobInternal(input);
	if (blob) {
		const bytes = blobBytesSync(blob);
		if (!bytes || blob.parts.some(part => part.store.kind === "file")) throw codedError("ERR_INVALID_ARG_TYPE", "File blob cannot be used here", TypeError);
		input = bytes;
	}
	if (!ArrayBuffer.isView(input) && !isAnyArrayBuffer(input)) return String(input).toWellFormed();
	try { return new TextDecoder("utf-8", { fatal: true, ignoreBOM: true }).decode(input); }
	catch { throw new SyntaxError(prefix + "Invalid UTF-8 byte sequence"); }
}

function normalizeIntegers(container: Dynamic): void {
	for (const key in container) {
		if (!Object.hasOwn(container, key)) continue;
		const value = container[key];
		if (typeof value === "object" && value !== null) {
			normalizeIntegers(value);
		} else if (typeof value === "number" && !Number.isSafeInteger(value) && py.isinstance(value, py.int)) {
			// Heap Python ints retain their exact magnitude but aren't unboxed JS
			// numbers. In particular, Number.isSafeInteger can be false for a safe
			// Python int. Unbox if representable; distinguish the two range errors.
			if (py.int.bit_length(value) > 64) throw new SyntaxError(intRange);
			const n = BigInt(py.str(value));
			if (n < -9223372036854775808n || n > 9223372036854775807n) throw new SyntaxError(intRange);
			if (n < -9007199254740991n || n > 9007199254740991n) {
				throw new SyntaxError(prefix + "Integer cannot be losslessly represented as a JavaScript number; it must be within +/-(2^53 - 1)");
			}
			container[key] = Number(value);
		}
	}
}

function parse(input: unknown): object {
	let text = inputText(input);
	if (text.charCodeAt(0) === 0xfeff) text = text.slice(1);
	const parser = tomllib();
	let data;
	try { data = parser.loads(text); }
	catch (e) {
		if (e instanceof parser.TOMLDecodeError) throw new SyntaxError(prefix + py.str(e));
		// Python rejects very long decimal integers before materializing the dict.
		if (e instanceof py.ValueError && py.str(e).startsWith("Exceeds the limit (")) throw new SyntaxError(intRange);
		throw e;
	}
	normalizeIntegers(data);
	return data;
}

function quote(s: string): string {
	// JSON and TOML basic strings share these escapes, except that JSON admits DEL.
	return JSON.stringify(s.toWellFormed()).replace(/\x7f/g, "\\u007f");
}
function omitted(v: unknown): boolean { return v === undefined || typeof v === "symbol" || typeof v === "function"; }
function unbox(v: Dynamic): Dynamic {
	if (v instanceof Number) return Number.prototype.valueOf.call(v);
	if (v instanceof String) return String.prototype.valueOf.call(v);
	if (v instanceof Boolean) return Boolean.prototype.valueOf.call(v);
	if (v instanceof BigInt) return BigInt.prototype.valueOf.call(v);
	return v;
}
function fraction(s: string): string { return s.replace(/(\.\d*?)0+(?=Z?$)/, "$1").replace(/\.(?=Z?$)/, ""); }

function temporalToken(v: Dynamic): string | undefined {
	if (v instanceof Date) {
		if (!Number.isFinite(v.getTime())) throw new Error("TOML.stringify cannot serialize an invalid Date");
		if (v.getUTCFullYear() < 0 || v.getUTCFullYear() > 9999) throw new Error("TOML.stringify cannot serialize a Date outside years 0000-9999");
		return fraction(v.toISOString());
	}
	const dt = datetime();
	if (v instanceof dt.datetime && v.tzinfo !== null) {
		return fraction(v.astimezone(dt.timezone.utc).isoformat().replace(/\+00:00$/, "Z"));
	}
	if (v instanceof dt.date || v instanceof dt.time) return fraction(v.isoformat());
	return undefined;
}

// Snapshot own properties once. Both the decision to use [[tables]] and the need
// to emit scalar keys before nested sections depend on the contents of a table.
// Re-reading properties while emitting would invoke getters a second time.
type Table = { entries: [string, Node][] };
type Node = string | Node[] | Table;
function table(node: Node): node is Table { return typeof node !== "string" && !Array.isArray(node); }
function tables(node: Node): node is Table[] { return Array.isArray(node) && node.length > 0 && node.every(table); }

function nodeOf(v: Dynamic, path: Set<object>, key: string | null): Node {
	v = unbox(v);
	if (v === null) throw new Error(key === null ? "TOML cannot represent null in an array" : "TOML cannot represent null (key '" + key + "'); remove the key or use a sentinel value");
	switch (typeof v) {
		case "boolean": return v ? "true" : "false";
		case "string": return quote(v);
		case "number": {
			if (Number.isNaN(v)) return "nan";
			if (v === Infinity) return "inf";
			if (v === -Infinity) return "-inf";
			if (Object.is(v, -0)) return "-0.0";
			const s = String(v);
			return !Number.isSafeInteger(v) && Number.isInteger(v) && !s.includes("e") ? s + ".0" : s;
		}
		case "bigint": throw new Error("TOML.stringify cannot serialize BigInt");
		case "undefined": throw new Error("TOML cannot represent undefined in an array");
		case "function": throw new Error("TOML cannot represent a function in an array");
		case "symbol": throw new Error("TOML cannot represent a symbol in an array");
	}
	const date = temporalToken(v);
	if (date !== undefined) return date;
	if (path.has(v)) throw new Error("Converting circular structure to TOML");
	path.add(v);
	let node: Node;
	if (Array.isArray(v)) {
		const items: Node[] = [];
		for (let i = 0, n = v.length; i < n; i++) items.push(nodeOf(v[i], path, null));
		node = items;
	} else {
		const entries: [string, Node][] = [];
		for (const k of Object.keys(v)) {
			const item = v[k];
			if (!omitted(item)) entries.push([/^[A-Za-z0-9_-]+$/.test(k) ? k : quote(k), nodeOf(item, path, k)]);
		}
		node = { entries };
	}
	path.delete(v);
	return node;
}

function inline(node: Node): string {
	if (typeof node === "string") return node;
	if (Array.isArray(node)) return "[" + node.map(inline).join(", ") + "]";
	return node.entries.length ? "{ " + node.entries.map(([k, v]) => k + " = " + inline(v)).join(", ") + " }" : "{}";
}
function emit(out: string[], t: Table, path: string, arrayItem: boolean): void {
	const lines: string[] = [];
	for (const [k, v] of t.entries) if (!table(v) && !tables(v)) lines.push(k + " = " + inline(v));
	// A header with only child sections is implicit, except when it starts an array element.
	if (path && (arrayItem || lines.length || !t.entries.length)) lines.unshift(arrayItem ? "[[" + path + "]]" : "[" + path + "]");
	if (lines.length) out.push(lines.join("\n"));
	for (const [k, v] of t.entries) {
		const child = path ? path + "." + k : k;
		if (table(v)) emit(out, v, child, false);
		else if (tables(v)) for (const item of v) emit(out, item, child, true);
	}
}

function stringify(value: unknown, replacer?: unknown, _space?: unknown): string | undefined {
	if (omitted(value)) return undefined;
	if (replacer != null) throw new Error("TOML.stringify does not support the replacer argument");
	const v = unbox(value);
	if (!v || typeof v !== "object" || Array.isArray(v) || v instanceof Date || v instanceof datetime().date || v instanceof datetime().time) {
		throw new Error("TOML.stringify expects an object at the top level (a TOML document is a table)");
	}
	const out: string[] = [];
	emit(out, nodeOf(v, new Set(), null) as Table, "", false);
	return out.length ? out.join("\n\n") + "\n" : "";
}

export const TOML = { parse, stringify };
