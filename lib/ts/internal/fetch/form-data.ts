// internal:fetch/form-data — `FormData` with Bun's extensions (`length`, `toJSON`,
// `FormData.from`), its `multipart/form-data` serialization (as a blob whose file parts share
// the entries' stores) and the multipart and urlencoded parsers behind `Body.formData()`,
// `Blob.prototype.formData` and `FormData.from`. The multipart parser follows Bun's
// (src/runtime/webcore/FormData.rs): header lines are read until both `name` and `filename`
// are known, and a file part without a usable `Content-Type` gets the type of its file name's
// extension or of its sniffed image signature.

import { codedError } from "internal:errors";
import { mimeTypeOfFileName, sniffMimeType } from "internal:mime-types";
import {
	type BlobInternal,
	Blob,
	BytesStore,
	blobInternal,
	blobBytesSync,
	createBlobFromStore,
	registerFormDataParser,
	renamedBlob,
} from "internal:blob";
import {
	type Dynamic,
	copyBytes,
	decodeUtf8,
	indexOfBytes,
	isAnyArrayBuffer,
	notEnoughArguments,
	setLength,
	utf8,
	webidl,
} from "internal:webstreams/util";
import { URLSearchParams } from "node:url";
import { ObjectCreate, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor } from "internal:primordials";

type Entry = { name: string; value: string | BlobInternal; filename: string | undefined };

export class FormDataInternal {
	entries: Entry[] = [];
}

let entriesOf: (value: unknown) => FormDataInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The entry list of a `FormData`, or `undefined`. */
export function formDataInternal(value: unknown): FormDataInternal | undefined {
	return entriesOf(value);
}

const CREATE = Symbol("create");

function receiverError(method: string): TypeError {
	return new TypeError(`FormData.prototype.${method} can only be called on a FormData`);
}

/** An entry from `append`/`set` arguments. */
function makeEntry(args: IArguments | unknown[], count: number): Entry {
	if (count < 2) throw notEnoughArguments();
	const name = String(args[0]);
	const value = args[1];
	const blob = blobInternal(value);
	if (blob !== undefined) {
		const filename = count > 2 && args[2] !== undefined ? String(args[2]) : undefined;
		return { name, value: blob, filename };
	}
	if (count > 2 && args[2] !== undefined) throw new TypeError("Expected argument to be a Blob.");
	return { name, value: String(value), filename: undefined };
}

/** The value `get`/iteration report: strings as is, blobs as a `File` named after the entry. */
function entryValue(entry: Entry): string | Blob {
	const value = entry.value;
	if (typeof value === "string") return value;
	return renamedBlob(value, value.isFile ? value.name : entry.filename);
}

export class FormData {
	#f: FormDataInternal;

	static {
		entriesOf = (value) => (isObject(value) && #f in value ? value.#f : undefined);
	}

	constructor(form: Dynamic = undefined) {
		if (form === CREATE) {
			this.#f = arguments[1] as FormDataInternal;
			return;
		}
		this.#f = new FormDataInternal();
	}

	append(name: unknown, value: unknown): void {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("append");
		data.entries.push(makeEntry(arguments, arguments.length));
	}

	delete(name: unknown): void {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("delete");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = String(name);
		data.entries = data.entries.filter((entry) => entry.name !== key);
	}

	get(name: unknown): string | Blob | null {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("get");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = String(name);
		for (const entry of data.entries) if (entry.name === key) return entryValue(entry);
		return null;
	}

	getAll(name: unknown): (string | Blob)[] {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("getAll");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = String(name);
		const out: (string | Blob)[] = [];
		for (const entry of data.entries) if (entry.name === key) out.push(entryValue(entry));
		return out;
	}

	has(name: unknown): boolean {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("has");
		if (arguments.length < 1) throw notEnoughArguments();
		const key = String(name);
		return data.entries.some((entry) => entry.name === key);
	}

	set(name: unknown, value: unknown): void {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("set");
		const entry = makeEntry(arguments, arguments.length);
		const index = data.entries.findIndex((existing) => existing.name === entry.name);
		if (index === -1) {
			data.entries.push(entry);
			return;
		}
		data.entries[index] = entry;
		data.entries = data.entries.filter((existing, position) => position <= index || existing.name !== entry.name);
	}

	entries(): IterableIterator<[string, string | Blob]> {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("entries");
		return createFormDataIterator(data, "entries");
	}

	keys(): IterableIterator<string> {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("keys");
		return createFormDataIterator(data, "keys");
	}

	values(): IterableIterator<string | Blob> {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("values");
		return createFormDataIterator(data, "values");
	}

	forEach(callback: Dynamic, thisArg: unknown = undefined): void {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("forEach");
		if (typeof callback !== "function") throw new TypeError("FormData.prototype.forEach requires a function");
		for (let index = 0; index < data.entries.length; index++) {
			const entry = data.entries[index];
			callback.call(thisArg, entryValue(entry), entry.name, this);
		}
	}

	toJSON(): Record<string, unknown> {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("toJSON");
		const out: Record<string, unknown> = {};
		for (const entry of data.entries) {
			const value = entryValue(entry);
			if (Object.hasOwn(out, entry.name)) {
				const existing = out[entry.name];
				if (Array.isArray(existing)) existing.push(value);
				else out[entry.name] = [existing, value];
			} else {
				out[entry.name] = value;
			}
		}
		return out;
	}

	/** Replaced below by `entries` itself; declared here so the class has it before the alias is installed. */
	[Symbol.iterator](): IterableIterator<unknown> {
		return this.entries();
	}

	get length(): number {
		const data = entriesOf(this);
		if (data === undefined) throw receiverError("length");
		return data.entries.length;
	}

	static from(input: unknown, boundary: unknown = undefined): FormData {
		if (input === undefined) throw codedError("ERR_INVALID_ARG_TYPE", "input must not be empty", TypeError);
		let bytes: Uint8Array;
		if (typeof input === "string") {
			bytes = utf8(input);
		} else if (ArrayBuffer.isView(input) || isAnyArrayBuffer(input)) {
			// Parsed files keep these bytes as their store, so the caller's buffer is copied.
			bytes = copyBytes(input);
		} else {
			const blob = blobInternal(input);
			const sync = blob === undefined ? null : blobBytesSync(blob);
			if (sync === null) throw codedError("ERR_INVALID_ARG_TYPE", "input must be a string or ArrayBufferView", TypeError);
			bytes = sync;
		}
		if (boundary === undefined) return parseUrlEncoded(bytes);
		const result = parseMultipart(bytes, utf8(String(boundary)));
		if (typeof result === "string") throw new Error(`${result} while parsing FormData`);
		return result;
	}
}

/** A `FormData` over `entries` (taken). */
function formDataFrom(entries: Entry[]): FormData {
	const data = new FormDataInternal();
	data.entries = entries;
	return new FormData(CREATE, data);
}

// ---------------------------------------------------------------------------------------
// Iterators.
// ---------------------------------------------------------------------------------------

type IteratorState = { data: FormDataInternal; kind: "entries" | "keys" | "values"; index: number };

const kIteratorState = Symbol("FormDataIterator.state");

const iteratorPrototype = ObjectCreate(Iterator.prototype, {
	next: {
		value: function next(this: Dynamic): IteratorResult<unknown> {
			const state: IteratorState | undefined = isObject(this) ? this[kIteratorState] : undefined;
			if (state === undefined) throw new TypeError("next() called on an incompatible receiver");
			const entry = state.data.entries[state.index];
			if (entry === undefined) return { value: undefined, done: true };
			state.index++;
			if (state.kind === "keys") return { value: entry.name, done: false };
			const value = entryValue(entry);
			return { value: state.kind === "values" ? value : [entry.name, value], done: false };
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
	[Symbol.toStringTag]: { value: "FormData Iterator", writable: false, enumerable: false, configurable: true },
});

function createFormDataIterator(data: FormDataInternal, kind: IteratorState["kind"]): Dynamic {
	const iterator = Object.create(iteratorPrototype);
	Object.defineProperty(iterator, kIteratorState, { value: { data, kind, index: 0 }, writable: false, enumerable: false, configurable: false });
	return iterator;
}

// ---------------------------------------------------------------------------------------
// Serialization.
// ---------------------------------------------------------------------------------------

const HEX = "0123456789abcdef";

function newBoundary(): string {
	let out = "----WebKitFormBoundary";
	for (let i = 0; i < 32; i++) out += HEX[Math.floor(Math.random() * 16)];
	return out;
}

/** Bun's escaping of names and file names in `Content-Disposition`. */
function escapeDispositionValue(text: string): string {
	return text.replace(/["\r\n]/g, (char) => (char === '"' ? "%22" : char === "\r" ? "%0D" : "%0A"));
}

/** The `multipart/form-data` body of `data`, as a blob (file parts share their stores), and its content type. */
export function serializeMultipart(data: FormDataInternal): { body: Blob; contentType: string } {
	const boundary = newBoundary();
	const pieces: unknown[] = [];
	for (const entry of data.entries) {
		const name = entry.name.replace(/\r\n|\r|\n/g, "\r\n");
		let head = `--${boundary}\r\nContent-Disposition: form-data; name="${escapeDispositionValue(name)}"`;
		const value = entry.value;
		if (typeof value === "string") {
			pieces.push(`${head}\r\n\r\n`, value.replace(/\r\n|\r|\n/g, "\r\n"), "\r\n");
			continue;
		}
		const filename = entry.filename !== undefined ? entry.filename : value.isFile && value.name !== undefined ? value.name : "";
		head += `; filename="${escapeDispositionValue(filename)}"\r\nContent-Type: ${value.type === "" ? "application/octet-stream" : value.type}\r\n\r\n`;
		pieces.push(head, value.object, "\r\n");
	}
	pieces.push(`--${boundary}--\r\n`);
	return { body: new Blob(pieces), contentType: `multipart/form-data; boundary=${boundary}` };
}

// ---------------------------------------------------------------------------------------
// Parsing.
// ---------------------------------------------------------------------------------------

/** `application/x-www-form-urlencoded` parsing. */
export function parseUrlEncoded(bytes: Uint8Array): FormData {
	const params = new URLSearchParams(decodeUtf8(bytes));
	const entries: Entry[] = [];
	for (const [name, value] of params) entries.push({ name, value, filename: undefined });
	return formDataFrom(entries);
}

const CRLF = utf8("\r\n");
const HEADER_END = utf8("\r\n\r\n");

function lastIndexOfBytes(haystack: Uint8Array, needle: Uint8Array): number {
	let found = -1;
	for (let at = indexOfBytes(haystack, needle, 0); at !== -1; at = indexOfBytes(haystack, needle, at + 1)) found = at;
	return found;
}

function latin1(bytes: Uint8Array, start: number, end: number): string {
	let out = "";
	for (let i = start; i < end; i++) out += String.fromCharCode(bytes[i]);
	return out;
}

function trimChars(text: string, chars: string): string {
	let start = 0;
	let end = text.length;
	while (start < end && chars.includes(text[start])) start++;
	while (end > start && chars.includes(text[end - 1])) end--;
	return text.slice(start, end);
}

/**
 * `multipart/form-data` parsing of `bytes` with `boundary`; a string is the parse error
 * ("missing final boundary", …).
 */
export function parseMultipart(bytes: Uint8Array, boundary: Uint8Array): FormData | string {
	if (boundary.length + 4 > 76) return "boundary is too long";
	const dashes = utf8("--");
	const finalBoundary = new Uint8Array(boundary.length + 4);
	finalBoundary.set(dashes, 0);
	finalBoundary.set(boundary, 2);
	finalBoundary.set(dashes, boundary.length + 2);
	const finalIndex = lastIndexOfBytes(bytes, finalBoundary);
	if (finalIndex === -1) return "missing final boundary";
	const input = bytes.subarray(0, finalIndex);
	const separator = new Uint8Array(boundary.length + 4);
	separator.set(dashes, 0);
	separator.set(boundary, 2);
	separator.set(CRLF, boundary.length + 2);
	// Split on the separator; the text before the first one is skipped.
	const chunks: Uint8Array[] = [];
	let at = indexOfBytes(input, separator, 0);
	if (at === -1) return formDataFrom([]);
	for (;;) {
		const start = at + separator.length;
		const next = indexOfBytes(input, separator, start);
		chunks.push(input.subarray(start, next === -1 ? input.length : next));
		if (next === -1) break;
		at = next;
	}
	const entries: Entry[] = [];
	const store = new BytesStore(bytes);
	for (const chunk of chunks) {
		const headerEnd = indexOfBytes(chunk, HEADER_END, 0);
		if (headerEnd === -1) return "is missing header end";
		let header = chunk.subarray(0, headerEnd + 2);
		let body = chunk.subarray(headerEnd + 4);
		let name = "";
		let filename: string | undefined;
		let contentType = "";
		while (header.length > 0 && (filename === undefined || name.length === 0)) {
			const lineEnd = indexOfBytes(header, CRLF, 0);
			if (lineEnd === -1) return "is missing header line end";
			const line = latin1(header, 0, lineEnd);
			header = header.subarray(lineEnd + 2);
			const colon = line.indexOf(":");
			if (colon === -1) return "is missing header colon separator";
			const key = line.slice(0, colon).toLowerCase();
			let value = line.slice(colon + 1);
			if (key === "content-disposition") {
				value = trimChars(value, " \t");
				if (value.slice(0, 10).toLowerCase() === "form-data;") value = trimChars(value.slice(10), " \t");
				for (;;) {
					const eq = value.indexOf("=");
					if (eq === -1) break;
					const paramKey = trimChars(value.slice(0, eq), " \t;").toLowerCase();
					value = value.slice(eq + 1);
					if (value.startsWith('"')) value = value.slice(1);
					let i = 0;
					let fieldValue = value;
					for (; i < fieldValue.length; i++) {
						const char = fieldValue[i];
						if (char === '"') {
							fieldValue = fieldValue.slice(0, i);
							break;
						}
						if (char === "\\" && fieldValue[i + 1] === '"') i++;
					}
					value = value.slice(Math.min(i + 1, value.length));
					const decoded = decodeUtf8(Uint8Array.from(fieldValue, (c) => c.charCodeAt(0)), false);
					if (paramKey === "name") name = decoded;
					else if (paramKey === "filename") filename = decoded;
					if (name.length > 0 && filename !== undefined) break;
					const semi = value.indexOf(";");
					if (semi === -1) break;
					value = value.slice(semi + 1);
				}
			} else if (value.length > 0 && contentType.length === 0 && key === "content-type") {
				const trimmed = trimChars(value, "; \t");
				if (/^[\t\x20-\x7e]*$/.test(trimmed)) contentType = trimmed;
			}
		}
		if (name.length === 0) continue;
		if (body.length >= 2 && body[body.length - 2] === 0x0d && body[body.length - 1] === 0x0a) body = body.subarray(0, body.length - 2);
		if (filename !== undefined) {
			let type = contentType;
			if (type.length === 0) type = (filename.length > 0 ? mimeTypeOfFileName(filename) : undefined) ?? sniffMimeType(body) ?? "";
			const blob = createBlobFromStore(store, body.byteOffset - bytes.byteOffset, body.length, type);
			const internal = blobInternal(blob) as BlobInternal;
			entries.push({ name, value: internal, filename: filename.length === 0 ? undefined : filename });
		} else {
			entries.push({ name, value: decodeUtf8(body), filename: undefined });
		}
	}
	return formDataFrom(entries);
}

/** The `boundary` parameter of a `multipart/form-data` content type, or `null`. */
function boundaryOf(contentType: string): string | null {
	const match = /;\s*boundary\s*=\s*(?:"([^"]*)"|([^;\s]*))/i.exec(contentType);
	if (match === null) return null;
	const value = match[1] ?? match[2];
	return value.length === 0 ? null : value;
}

function parseError(message: string): Error {
	return codedError("ERR_FORMDATA_PARSE_ERROR", message, TypeError);
}

/**
 * `Body.formData()` and `Blob.prototype.formData()`: parses `bytes` by the essence of
 * `contentType`. Bodies and blobs report failures differently, as in Bun.
 */
export function parseFormDataBody(bytes: Uint8Array, contentType: string, fromBlob: boolean): FormData {
	const essence = contentType.split(";")[0].trim().toLowerCase();
	if (essence === "multipart/form-data") {
		const boundary = boundaryOf(contentType);
		if (boundary !== null) {
			const result = parseMultipart(bytes, utf8(boundary));
			if (typeof result !== "string") return result;
			if (fromBlob) throw new Error(`FormData encoding failed: ${result}`);
			throw parseError(`FormData parse error ${result}`);
		}
	} else if (essence === "application/x-www-form-urlencoded") {
		return parseUrlEncoded(bytes);
	}
	if (fromBlob) throw new Error("Invalid encoding");
	throw parseError("Can't decode form data from body because of incorrect MIME type/boundary");
}

registerFormDataParser(parseFormDataBody);

webidl(FormData, "FormData", ["append", "delete", "get", "getAll", "has", "set", "entries", "keys", "values", "forEach"]);
{
	const proto = FormData.prototype;
	const toJSON = ObjectGetOwnPropertyDescriptor(proto, "toJSON") as PropertyDescriptor;
	ObjectDefineProperty(proto, "toJSON", { value: toJSON.value, writable: false, enumerable: true, configurable: false });
	setLength(proto.toJSON, 1);
	const length = ObjectGetOwnPropertyDescriptor(proto, "length") as PropertyDescriptor;
	ObjectDefineProperty(proto, "length", { get: length.get, enumerable: false, configurable: false });
	setLength(proto.append, 2);
	setLength(proto.set, 2);
	setLength(proto.forEach, 1);
	ObjectDefineProperty(proto, Symbol.iterator, { value: proto.entries, writable: true, enumerable: false, configurable: true });
	ObjectDefineProperty(FormData, "from", { value: FormData.from, writable: false, enumerable: true, configurable: false });
}
