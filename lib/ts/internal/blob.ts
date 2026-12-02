// internal:blob — `Blob` and `File` (W3C File API) with Bun's extensions.
//
// A blob is a list of parts, each a range of an immutable *store*. Construction copies the
// bytes of strings and buffer sources into one bytes store; blob parts and `slice()` reuse the
// stores of the blob they come from, so slicing never copies. A store only has to report its
// size and read a range: the bytes store answers synchronously, and a file-backed store
// (`Bun.file`) answers asynchronously and adds the BunFile operations (`exists`, `stat`,
// `write`, `writer`, `unlink`/`delete`), which a bytes store refuses as Bun does.
//
// As in Bun, `File` shares `Blob.prototype`: a `File` is a blob with a name and a modification
// time, `File.prototype === Blob.prototype`, and `instanceof File` tests for the name.

import { registerHostCloner } from "internal:clone";
import { codedError } from "internal:errors";
import * as natives from "internal:modules";
import type * as ImageModule from "internal:bun/image";
import type * as MimeTypes from "internal:mime-types";
import {
	type Dynamic,
	concatBytes,
	decodeUtf8,
	exactBuffer,
	isAnyArrayBuffer,
	redefineInOrder,
	setLength,
	setName,
	utf8,
	viewBytes,
} from "internal:webstreams/util";
import type * as Readable from "internal:webstreams/readable";
import { ObjectDefineProperty, SymbolFor } from "internal:primordials";

// ---------------------------------------------------------------------------------------
// Stores.
// ---------------------------------------------------------------------------------------

// `node:buffer` exposes Blob eagerly, but an untyped Blob needs none of Bun's MIME
// registry. Keep the module's canonical exports, including its one lazy known-names set.
let mimeTypes: typeof MimeTypes | undefined;
function mime(): typeof MimeTypes {
	return mimeTypes ??= natives.builtin("internal:mime-types");
}

/** Immutable byte storage behind blob parts. */
export interface BlobStore {
	/** `"bytes"` for memory, `"file"` for file-backed stores. */
	readonly kind: string;
	/** The store's size in bytes. */
	readonly size: number;
	readonly lastModified?: number;
	readonly reference?: { path: string } | { fd: number };
	/** The bytes `[offset, offset + length)`, or `null` when they can only be read asynchronously. */
	readSync(offset: number, length: number): Uint8Array | null;
	/** The bytes `[offset, offset + length)`. */
	read(offset: number, length: number): Promise<Uint8Array>;
	stream?(offset: number, length: number): Readable.ReadableStreamInternal;
	/** BunFile operations; absent on a bytes store. */
	exists?(): Promise<boolean>;
	stat?(): Dynamic;
	write?(blob: Blob, data: unknown, options: unknown): Dynamic;
	writer?(blob: Blob, options: unknown): Dynamic;
	unlink?(): Promise<undefined>;
}

/** Bytes in memory. `bytes` is never written to after the store is made. */
export class BytesStore implements BlobStore {
	readonly kind = "bytes";
	readonly bytes: Uint8Array;

	constructor(bytes: Uint8Array) {
		this.bytes = bytes;
	}

	get size(): number {
		return this.bytes.length;
	}

	readSync(offset: number, length: number): Uint8Array {
		return offset === 0 && length === this.bytes.length ? this.bytes : this.bytes.subarray(offset, offset + length);
	}

	read(offset: number, length: number): Promise<Uint8Array> {
		return Promise.resolve(this.readSync(offset, length));
	}
}

type Part = { store: BlobStore; offset: number; length: number };

/** `lastModified` of a blob that is not a file (2^52 - 1, as Bun reports). */
const NOT_A_FILE_TIME = 4503599627370495;

/** Bun's unresolved file length. Slicing uses this bound until size or exists() resolves it. */
export const UNKNOWN_FILE_SIZE = 4503599627370495;

export class BlobInternal {
	parts: Part[];
	rawSize: number;
	type: string;
	/** `typeKnown` once read or assigned: checking `type` loads the MIME registry, which the
	 * blobs made at start-up (`Bun.stdout`) never need. */
	#typeKnown: boolean | undefined;
	/** The file name (`File` objects; a blob's `name` can be assigned a string). */
	name: string | undefined = undefined;
	lastModified = NOT_A_FILE_TIME;
	/** Whether the blob was made as a `File` (`instanceof File`). */
	isFile = false;
	object!: Blob;

	constructor(parts: Part[], size: number, type: string, typeKnown?: boolean) {
		this.parts = parts;
		this.rawSize = size;
		this.type = type;
		this.#typeKnown = typeKnown;
	}

	/** Whether `type` is one of Bun's interned names (a slice without a type of its own keeps it). */
	get typeKnown(): boolean {
		return this.#typeKnown ??= this.type !== "" && (mime().isKnownMimeType(this.type) || mime().isCanonicalMimeType(this.type));
	}

	set typeKnown(known: boolean) {
		this.#typeKnown = known;
	}

	get size(): number {
		if (this.rawSize === UNKNOWN_FILE_SIZE) {
			const part = this.parts[0];
			if (part?.store.kind === "file") {
				this.rawSize = part.store.size;
				this.parts = [{ store: part.store, offset: part.offset, length: this.rawSize }];
			}
		}
		return this.rawSize;
	}
}

let blobOf: (value: unknown) => BlobInternal | undefined;
let wrapperBlobOf: (value: unknown) => BlobInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The byte backing of a Blob, File, or another object that carries Blob data. */
export function blobInternal(value: unknown): BlobInternal | undefined {
	return blobOf(value) ?? wrapperBlobOf(value);
}

/** Holds Blob bytes for an object with a separate public prototype. */
export class BlobBacked {
	#blob: BlobInternal;

	static {
		wrapperBlobOf = value => isObject(value) && #blob in value ? value.#blob : undefined;
	}

	constructor(bytes: Uint8Array, type: string) {
		this.#blob = blobOf(createBlob(bytes, type))!;
	}
}

/** Whether `value` is a `Blob` (or `File`). */
export function isBlob(value: unknown): value is Blob {
	return blobOf(value) !== undefined;
}

const CREATE = Symbol("create");
const FILE_REFERENCE = SymbolFor("x2.bun.file.reference");

function attachFileReference(object: Blob, internal: BlobInternal): void {
	const reference = internal.parts.length === 1 ? internal.parts[0].store.reference : undefined;
	if (reference !== undefined) ObjectDefineProperty(object, FILE_REFERENCE, { value: reference });
}

/**
 * Bun's normalization of a `type` option: printable ASCII only (anything else is ""), a known
 * name in its canonical spelling (`text/plain` → `text/plain;charset=utf-8`), else lower-cased.
 * `known` tells whether the input was exactly one of Bun's interned names.
 */
export function blobTypeOf(value: unknown): { type: string; known: boolean } {
	if (typeof value !== "string") return { type: "", known: false };
	for (let i = 0; i < value.length; i++) {
		const unit = value.charCodeAt(i);
		if (unit < 0x20 || unit > 0x7e) return { type: "", known: false };
	}
	if (value === "") return { type: "", known: false };
	const types = mime();
	const canonical = types.canonicalMimeType(value);
	if (canonical !== undefined) return { type: canonical, known: true };
	return { type: value.toLowerCase(), known: types.isKnownMimeType(value) };
}

/** Appends the parts of a `blobParts` sequence element, merging adjacent bytes. */
function collectParts(sequence: Dynamic): { parts: Part[]; size: number } {
	const parts: Part[] = [];
	let pending: Uint8Array[] = [];
	let pendingSize = 0;
	let size = 0;
	const flush = (): void => {
		if (pendingSize === 0) return;
		const bytes = concatBytes(pending, pendingSize);
		parts.push({ store: new BytesStore(bytes), offset: 0, length: bytes.length });
		size += bytes.length;
		pending = [];
		pendingSize = 0;
	};
	const addBytes = (bytes: Uint8Array): void => {
		if (bytes.length === 0) return;
		pending.push(bytes);
		pendingSize += bytes.length;
	};
	for (let i = 0; i < sequence.length; i++) {
		const element = sequence[i];
		if (element === undefined || element === null) continue;
		const blob = blobInternal(element);
		if (blob !== undefined) {
			// Bun preserves a lone disk store, but only in-memory bytes participate in joins.
			if (blob.parts.length === 1 && blob.parts[0].store.kind === "file" && sequence.length !== 1) continue;
			flush();
			for (const part of blob.parts) parts.push(part);
			size += blob.rawSize;
		} else if (typeof element === "string") {
			addBytes(utf8(element));
		} else if (ArrayBuffer.isView(element) || isAnyArrayBuffer(element)) {
			addBytes(viewBytes(element).slice());
		} else {
			addBytes(utf8(String(element)));
		}
	}
	flush();
	return { parts, size };
}

/** The parts covering `[start, end)` of `parts`. */
function sliceParts(parts: readonly Part[], start: number, end: number): Part[] {
	const out: Part[] = [];
	let position = 0;
	for (const part of parts) {
		const partEnd = position + part.length;
		if (partEnd > start && position < end) {
			const from = Math.max(start, position) - position;
			const to = Math.min(end, partEnd) - position;
			out.push({ store: part.store, offset: part.offset + from, length: to - from });
		}
		position = partEnd;
		if (position >= end) break;
	}
	return out;
}

/** A relative index of `slice()` clamped to `[0, size]`; Bun ignores arguments that are not numbers. */
function relativeIndex(value: unknown, size: number, fallback: number): number {
	if (typeof value !== "number") return fallback;
	const number = Math.trunc(value);
	if (Number.isNaN(number)) return 0;
	if (number < 0) return Math.max(size + number, 0);
	return Math.min(number, size);
}

/** The blob's bytes when every store can answer synchronously, else `null`. */
export function blobBytesSync(blob: BlobInternal): Uint8Array | null {
	const parts = blob.parts;
	if (parts.length === 1) return parts[0].store.readSync(parts[0].offset, parts[0].length);
	const chunks: Uint8Array[] = [];
	for (const part of parts) {
		const bytes = part.store.readSync(part.offset, part.length);
		if (bytes === null) return null;
		chunks.push(bytes);
	}
	return concatBytes(chunks, blob.size);
}

/** Synchronous hash input: `undefined` for non-Blobs, `null` for file-backed Blobs. */
export function hashBlobBytes(value: unknown): Uint8Array | null | undefined {
	const blob = blobInternal(value);
	return blob === undefined ? undefined : blobBytesSync(blob);
}

/** The blob's bytes. The result may share a bytes store's memory: callers must not write to it. */
export function blobBytes(blob: BlobInternal): Promise<Uint8Array> {
	const bytes = blobBytesSync(blob);
	if (bytes !== null) return Promise.resolve(bytes);
	if (blob.parts.length === 1) {
		const part = blob.parts[0];
		return part.store.read(part.offset, part.length);
	}
	return Promise.all(blob.parts.map((part) => part.store.read(part.offset, part.length))).then((chunks) => concatBytes(chunks));
}

/** A copy of the blob's bytes the caller owns. */
function ownedBytes(blob: BlobInternal): Promise<Uint8Array> {
	return blobBytes(blob).then((bytes) => (blob.parts.length === 1 && blob.parts[0].store.kind === "bytes" ? bytes.slice() : bytes));
}

/** A new blob over `bytes` (taken, not copied) with an already normalized `type`. */
export function createBlob(bytes: Uint8Array, type: string): Blob {
	const internal = new BlobInternal([{ store: new BytesStore(bytes), offset: 0, length: bytes.length }], bytes.length, type);
	return new Blob(CREATE, internal);
}

/** A new blob over parts of stores (used by file-backed blobs and FormData parsing). */
export function createBlobFromStore(store: BlobStore, offset: number, length: number, type: string): Blob {
	return new Blob(CREATE, new BlobInternal([{ store, offset, length }], length, type));
}

/** A new `File` over `bytes` (taken, not copied). */
export function createFile(bytes: Uint8Array, name: string | undefined, type: string, lastModified: number): Blob {
	const internal = new BlobInternal([{ store: new BytesStore(bytes), offset: 0, length: bytes.length }], bytes.length, type);
	internal.name = name;
	internal.lastModified = lastModified;
	internal.isFile = true;
	return new Blob(CREATE, internal);
}

/** A copy of `blob` sharing its stores, named `name` (FormData entries). */
export function renamedBlob(blob: BlobInternal, name: string | undefined): Blob {
	const copy = new BlobInternal(blob.parts, blob.rawSize, blob.type, blob.typeKnown);
	copy.name = name;
	copy.lastModified = blob.isFile ? blob.lastModified : 0;
	copy.isFile = true;
	return new Blob(CREATE, copy);
}

let streamSupport: typeof Readable | undefined;

/** A stream over the blob's contents: one `Uint8Array` chunk (a default stream, as in Bun). */
export function blobStream(blob: BlobInternal): Readable.ReadableStreamInternal {
	const part = blob.parts.length === 1 ? blob.parts[0] : undefined;
	if (part?.store.stream !== undefined) return part.store.stream(part.offset, part.length);
	// `node:buffer` re-exports Blob even in programs that never create a stream.
	// Resolve the stream implementation only when a store needs the default stream.
	const { createReadableStream, defaultControllerClose, defaultControllerEnqueue } =
		streamSupport ??= natives.builtin("internal:webstreams/readable");
	let stream!: Readable.ReadableStreamInternal;
	let started = false;
	stream = createReadableStream(
		() => undefined,
		() => {
			if (started) return Promise.resolve(undefined);
			started = true;
			return blobBytes(blob).then((bytes) => {
				const controller = stream.controller as Readable.DefaultControllerInternal;
				if (bytes.length > 0) defaultControllerEnqueue(controller, bytes.slice());
				defaultControllerClose(controller);
			});
		},
		() => Promise.resolve(undefined),
		0,
	);
	return stream;
}

function readOnlyError(): Error {
	return codedError("ERR_INVALID_ARG_TYPE", "Cannot write to a Blob backed by bytes, which are always read-only", TypeError);
}

function receiverError(method: string): TypeError {
	return new TypeError(`Blob.prototype.${method} can only be called on a Blob`);
}

/** The one store of a single-store blob that offers `operation`, for the BunFile methods. */
function fileStore(blob: BlobInternal, operation: keyof BlobStore): BlobStore | undefined {
	if (blob.parts.length !== 1) return undefined;
	const store = blob.parts[0].store;
	return typeof store[operation] === "function" ? store : undefined;
}

/** `FormData` parsing of a blob body, registered by `internal:fetch/form-data`. */
/** Parses `bytes` of content type `type` into a FormData; `fromBlob` selects Blob's errors over a body's. */
export type FormDataParser = (bytes: Uint8Array, type: string, fromBlob: boolean) => unknown;

let formDataParser: FormDataParser | undefined;

export function registerFormDataParser(parser: FormDataParser): void {
	formDataParser = parser;
}

// Resolve lazily so a Blob can construct an Image even before the Bun global is read.
let imageModule: typeof ImageModule | undefined;

export class Blob {
	#b: BlobInternal;

	static {
		blobOf = (value) => (isObject(value) && #b in value ? value.#b : undefined);
	}

	constructor(blobParts: Dynamic = undefined, options: Dynamic = undefined) {
		if (blobParts === CREATE) {
			this.#b = options as BlobInternal;
			attachFileReference(this, this.#b);
			this.#b.object = this;
			return;
		}
		let parts: Part[] = [];
		let size = 0;
		if (blobParts !== undefined && blobParts !== null) {
			if (!Array.isArray(blobParts)) throw codedError("ERR_INVALID_ARG_TYPE", "new Blob() expects an Array", TypeError);
			({ parts, size } = collectParts(blobParts));
		}
		let type = { type: "", known: false };
		if (options !== undefined && options !== null) {
			if (typeof options !== "object" && typeof options !== "function") {
				throw new TypeError("new Blob() expects an object as its second argument");
			}
			type = blobTypeOf(options.type);
		}
		const disk = parts.length === 1 && parts[0].store.kind === "file" ? blobOf(blobParts[0]) : undefined;
		const internal = new BlobInternal(parts, size, type.type || disk?.type || "", type.known || (!type.type && disk?.typeKnown === true));
		internal.name = disk?.name;
		internal.object = this;
		this.#b = internal;
		if (disk !== undefined) attachFileReference(this, internal);
	}

	get size(): number {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("size");
		return blob.size;
	}

	get type(): string {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("type");
		return blob.type;
	}

	get name(): string | undefined {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("name");
		return blob.name;
	}

	set name(value: unknown) {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("name");
		if (typeof value === "string") blob.name = value;
	}

	get lastModified(): number {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("lastModified");
		return blob.parts.length === 1 ? blob.parts[0].store.lastModified ?? blob.lastModified : blob.lastModified;
	}

	slice(start: unknown = undefined, end: unknown = undefined, contentType: unknown = undefined): Blob {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("slice");
		if (blob.rawSize === 0) return new Blob(CREATE, new BlobInternal([], 0, ""));
		// Bun takes a string in the first or second position as the content type.
		let first = start;
		let second = end;
		let typeArgument = contentType;
		if (typeof first === "string") {
			typeArgument = first;
			first = undefined;
			second = undefined;
		} else if (typeof second === "string") {
			typeArgument = second;
			second = undefined;
		}
		const size = blob.rawSize === Infinity ? UNKNOWN_FILE_SIZE : blob.rawSize;
		const from = relativeIndex(first, size, 0);
		const to = relativeIndex(second, size, size);
		const length = Math.max(to - from, 0);
		let type = "";
		let known = false;
		if (typeof typeArgument === "string") ({ type, known } = blobTypeOf(typeArgument));
		if (type === "" && blob.typeKnown) {
			type = blob.type;
			known = true;
		}
		const part = blob.parts.length === 1 ? blob.parts[0] : undefined;
		const parts = part?.store.kind === "file"
			? [{ store: part.store, offset: part.offset + from, length }]
			: length === 0 && blob.parts.length > 0
				? [{ store: blob.parts[0].store, offset: blob.parts[0].offset, length: 0 }]
				: sliceParts(blob.parts, from, from + length);
		const sliced = new BlobInternal(parts, length, type, known);
		sliced.name = blob.name;
		sliced.lastModified = blob.lastModified;
		sliced.isFile = blob.isFile;
		return new Blob(CREATE, sliced);
	}

	stream(chunkSize: unknown = undefined): Dynamic {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("stream");
		return blobStream(blob).object;
	}

	text(): Promise<string> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("text"));
		return blobBytes(blob).then((bytes) => decodeUtf8(bytes));
	}

	json(): Promise<unknown> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("json"));
		return blobBytes(blob).then((bytes) => JSON.parse(decodeUtf8(bytes)));
	}

	arrayBuffer(): Promise<ArrayBuffer> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("arrayBuffer"));
		return ownedBytes(blob).then(exactBuffer);
	}

	bytes(): Promise<Uint8Array> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("bytes"));
		return ownedBytes(blob);
	}

	formData(): Promise<unknown> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("formData"));
		return blobBytes(blob).then((bytes) => {
			const parse = formDataParser as FormDataParser;
			return parse(bytes, blob.type, true);
		});
	}

	image(options: unknown = undefined): InstanceType<typeof ImageModule.Image> {
		if (blobOf(this) === undefined) throw receiverError("image");
		const { Image } = imageModule ??= natives.builtin("internal:bun/image");
		return new Image(this, options);
	}

	exists(): Promise<boolean> {
		const blob = blobOf(this);
		if (blob === undefined) return Promise.reject(receiverError("exists"));
		const store = fileStore(blob, "exists");
		if (store === undefined) return Promise.resolve(true);
		// Like size, exists resolves the unbounded range even for a nonexistent file.
		const result = (store.exists as () => Promise<boolean>)();
		return result.then((present) => {
			if (blob.rawSize === UNKNOWN_FILE_SIZE) void blob.size;
			return present;
		});
	}

	stat(): unknown {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("stat");
		const store = fileStore(blob, "stat");
		return store === undefined ? undefined : (store.stat as () => unknown)();
	}

	write(data: unknown = undefined, options: unknown = undefined): unknown {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("write");
		const store = fileStore(blob, "write");
		if (store === undefined) throw readOnlyError();
		return (store.write as NonNullable<BlobStore["write"]>)(this, data, options);
	}

	writer(options: unknown = undefined): unknown {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("writer");
		const store = fileStore(blob, "writer");
		if (store === undefined) throw readOnlyError();
		return (store.writer as NonNullable<BlobStore["writer"]>)(this, options);
	}

	unlink(): Promise<undefined> {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("unlink");
		const store = fileStore(blob, "unlink");
		if (store === undefined) throw readOnlyError();
		return (store.unlink as () => Promise<undefined>)();
	}

	delete(): Promise<undefined> {
		const blob = blobOf(this);
		if (blob === undefined) throw receiverError("delete");
		const store = fileStore(blob, "unlink");
		if (store === undefined) throw readOnlyError();
		return (store.unlink as () => Promise<undefined>)();
	}
}

/** `new File(fileBits, fileName, options)`, constructing a `Blob` that carries a name. */
export const File = function File(this: unknown, fileBits: Dynamic, fileName: Dynamic, options: Dynamic = undefined): Blob {
	if (arguments.length < 2) throw codedError("ERR_INVALID_ARG_TYPE", "new File(bits, name) expects at least 2 arguments", TypeError);
	let parts: Part[] = [];
	let size = 0;
	if (fileBits !== undefined && fileBits !== null) {
		if (!Array.isArray(fileBits)) throw codedError("ERR_INVALID_ARG_TYPE", "new File() expects an Array", TypeError);
		({ parts, size } = collectParts(fileBits));
	}
	let type = { type: "", known: false };
	let lastModified = Date.now();
	if (options !== undefined && options !== null) {
		if (typeof options !== "object" && typeof options !== "function") {
			throw new TypeError("new File() expects an object as its third argument");
		}
		type = blobTypeOf(options.type);
		if (options.lastModified !== undefined) {
			const time = Number(options.lastModified);
			lastModified = Number.isNaN(time) ? 0 : time;
		}
	}
	const disk = parts.length === 1 && parts[0].store.kind === "file" ? blobOf(fileBits[0]) : undefined;
	const internal = new BlobInternal(parts, size, type.type || disk?.type || "", type.known || (!type.type && disk?.typeKnown === true));
	internal.name = String(fileName);
	internal.lastModified = lastModified;
	internal.isFile = true;
	return new Blob(CREATE, internal);
} as unknown as { new (fileBits: Dynamic, fileName: Dynamic, options?: Dynamic): Blob; prototype: Blob };

ObjectDefineProperty(File, "prototype", { value: Blob.prototype, writable: false, enumerable: false, configurable: false });
ObjectDefineProperty(File, Symbol.hasInstance, {
	value: function (value: unknown): boolean {
		const blob = blobOf(value);
		return blob !== undefined && blob.isFile;
	},
	writable: false,
	enumerable: false,
	configurable: true,
});
setName((File as Dynamic)[Symbol.hasInstance], "[Symbol.hasInstance]");
setLength(File, 2);

// Bun's Blob members are enumerable and non-configurable, listed alphabetically before
// `constructor`.
{
	const proto = Blob.prototype;
	setLength(proto.slice, 2);
	setLength(proto.stream, 1);
	setLength(proto.write, 2);
	setLength(proto.writer, 1);
	const members = ["arrayBuffer", "bytes", "delete", "exists", "formData", "image", "json", "lastModified", "name", "size", "slice", "stat", "stream", "text", "type", "unlink", "write", "writer"];
	redefineInOrder(proto, members, (descriptor) => {
		descriptor.enumerable = true;
		descriptor.configurable = false;
	});
	redefineInOrder(proto, ["constructor"], () => {});
	ObjectDefineProperty(proto, Symbol.toStringTag, { value: "Blob", writable: false, enumerable: false, configurable: true });
}

// `structuredClone` copies a blob (or file) as a new object over the same immutable stores.
registerHostCloner((value: unknown) => {
	const blob = blobOf(value);
	if (blob === undefined) return undefined;
	const copy = new BlobInternal(blob.parts, blob.rawSize, blob.type, blob.typeKnown);
	copy.name = blob.name;
	copy.lastModified = blob.lastModified;
	copy.isFile = blob.isFile;
	return new Blob(CREATE, copy);
});
