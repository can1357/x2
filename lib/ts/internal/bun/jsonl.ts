// `Bun.JSONL`: JSON Lines, one JSON value per line (a value may span lines; two may not share
// one), each parsed as `JSON.parse` would. `parseChunk` reads a streaming window and never
// throws on bad input: it returns the values before the stop, `read` just after the last of
// them, `done` when only whitespace followed, and a `SyntaxError` when the stop was malformed
// input rather than a value cut off by the window's end. `parse` throws only when nothing
// parsed before an error. Typed arrays are read as UTF-8 with byte offsets; any other input
// as its string, with UTF-16 offsets. The scanner is native (`internal:jsonl`).

import * as native from "internal:jsonl";
import { ObjectDefineProperty } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `Bun.JSONL.parseChunk`'s result. */
type ParseChunkResult = { values: unknown[]; read: number; done: boolean; error: SyntaxError | null };

/** `internal:jsonl` stop states. */
const WHOLE = 0;
const MALFORMED = 2;

const decoder = new TextDecoder();
const encoder = new TextEncoder();

/** `value` as an offset into `length` units: truncated and clamped, `fallback` when absent. */
function offset(value: unknown, fallback: number, length: number): number {
	if (value === undefined) return fallback;
	const units = Math.trunc(Number(value));
	return Number.isNaN(units) ? 0 : Math.min(Math.max(units, 0), length);
}

/** Parses the JSON values of `input[start, end)`; a `start` past `end` reads nothing from `end`. */
function parseChunk(input: Dynamic, start?: number, end?: number): ParseChunkResult {
	const bytes = ArrayBuffer.isView(input) && !(input instanceof DataView)
		? new Uint8Array(input.buffer, input.byteOffset, input.byteLength)
		: undefined;
	const text: string = bytes === undefined ? String(input) : "";
	const length = bytes === undefined ? text.length : bytes.length;
	const last = offset(end, length, length);
	const first = Math.min(offset(start, 0, length), last);
	let values: unknown[];
	let read: number;
	let state: number;
	if (bytes === undefined) {
		[values, read, state] = native.parseChunk(text, first, last);
	} else {
		const window = bytes.subarray(first, last);
		const decoded = decoder.decode(window);
		[values, read, state] = native.parseChunk(decoded, 0, decoded.length);
		// ASCII decodes unit for unit; otherwise re-encode the consumed prefix to count its bytes.
		read = first + (decoded.length === window.length ? read : encoder.encode(decoded.slice(0, read)).length);
	}
	return { values, read, done: state === WHOLE, error: state === MALFORMED ? new SyntaxError("Failed to parse JSONL") : null };
}

/** The JSON values of `input`, up to its first malformed or incomplete one.
 * @throws {SyntaxError} When `input` is malformed before its first value. */
function parse(input: Dynamic): unknown[] {
	const { values, error } = parseChunk(input);
	if (error !== null && values.length === 0) throw error;
	return values;
}

export const JSONL = { parse, parseChunk };
ObjectDefineProperty(JSONL, Symbol.toStringTag, { value: "JSONL", configurable: true });
