// internal:fetch/body — the Fetch "body" machinery shared by `Response` and `Request`:
// extracting a body from a `BodyInit` (Bun's set: strings, buffer sources, blobs, FormData,
// URLSearchParams, streams, async iterables and async generator functions; anything else is
// its string), the lazily created `body` stream, `bodyUsed`, `clone()` and the consumers
// (`text`, `json`, `arrayBuffer`, `bytes`, `blob`, `formData`, Bun's `textStream`).
//
// A body that was never exposed as a stream is read straight from its source: a string or
// bytes in memory, or a blob's stores. `body` turns the source into a byte stream on first
// access, after which every consumer reads that stream.

import { codedError } from "internal:errors";
import { type BlobInternal, type Blob, blobBytes, blobBytesSync, blobInternal, blobStream, createBlob } from "internal:blob";
import { formDataInternal, parseFormDataBody, serializeMultipart } from "internal:fetch/form-data";
import { type HeaderList } from "internal:fetch/headers";
import {
	type ByteControllerInternal,
	type ReadableStreamInternal,
	acquireDefaultReader,
	byteControllerClose,
	byteControllerEnqueue,
	byteControllerRespond,
	createReadableByteStream,
	readAllChunks,
	readableInternal,
	readableStreamFromIterable,
	readableStreamTee,
} from "internal:webstreams/readable";
import { textDecoderTransform } from "internal:webstreams/encoding";
import { type Dynamic, concatBytes, copyBytes, decodeUtf8, exactBuffer, isAnyArrayBuffer, utf8 } from "internal:webstreams/util";
import { URLSearchParams } from "node:url";
import { ArrayPrototypePush } from "internal:primordials";

/** Where a body's bytes come from until it is exposed as a stream. */
type Source =
	| { kind: "text"; text: string }
	| { kind: "bytes"; bytes: Uint8Array }
	| { kind: "blob"; blob: BlobInternal }
	| { kind: "network"; openStream(): ReadableStreamInternal; read(): Promise<Consumed> }
	| { kind: "stream" };

export class BodyInternal {
	source: Source;
	/** The `body` stream, once created. A consumed network source need not have one. */
	stream: ReadableStreamInternal | null;
	/** Whether a consumer read the source without a stream. */
	used = false;
	/** The body's own content type (Bun: `text/plain;charset=utf-8` for any body in memory without one), or `null` for streams. */
	type: string | null;
	/** The content type a fresh headers list gets when it has none (blobs with a type, FormData, URLSearchParams). */
	headerType: string | null;

	constructor(source: Source, stream: ReadableStreamInternal | null, type: string | null, headerType: string | null) {
		this.source = source;
		this.stream = stream;
		this.type = type;
		this.headerType = headerType;
	}
}

const TEXT_TYPE = "text/plain;charset=utf-8";
const URLENCODED_TYPE = "application/x-www-form-urlencoded;charset=UTF-8";

/** Images encode synchronously when passed directly as request/response bodies. */
let imageBodyEncoder: ((value: unknown) => { bytes: Uint8Array; type: string } | undefined) | undefined;

export function registerImageBodyEncoder(encoder: NonNullable<typeof imageBodyEncoder>): void {
	imageBodyEncoder = encoder;
}

/**
 * `extract a body` from `init` (not `null`/`undefined`). Streams must be neither locked nor
 * disturbed.
 */
export function extractBody(init: unknown): BodyInternal {
	if (typeof init === "string") return new BodyInternal({ kind: "text", text: init }, null, TEXT_TYPE, null);
	if (ArrayBuffer.isView(init) || isAnyArrayBuffer(init)) return new BodyInternal({ kind: "bytes", bytes: copyBytes(init) }, null, TEXT_TYPE, null);
	const blob = blobInternal(init);
	if (blob !== undefined) {
		return new BodyInternal({ kind: "blob", blob }, null, blob.type === "" ? TEXT_TYPE : blob.type, blob.type === "" ? null : blob.type);
	}
	const image = imageBodyEncoder?.(init);
	if (image) return new BodyInternal({ kind: "bytes", bytes: image.bytes }, null, image.type, image.type);
	const form = formDataInternal(init);
	if (form !== undefined) {
		const { body, contentType } = serializeMultipart(form);
		return new BodyInternal({ kind: "blob", blob: blobInternal(body) as BlobInternal }, null, contentType, contentType);
	}
	if (init instanceof URLSearchParams) return new BodyInternal({ kind: "text", text: init.toString() }, null, URLENCODED_TYPE, URLENCODED_TYPE);
	const stream = readableInternal(init);
	if (stream !== undefined) {
		if (stream.reader !== undefined || stream.disturbed) throw new TypeError("Body object should not be disturbed or locked");
		return new BodyInternal({ kind: "stream" }, stream, null, null);
	}
	if (init !== null && typeof init === "object" && (Symbol.asyncIterator in init || (Symbol.iterator in init && !Array.isArray(init)))) {
		return new BodyInternal({ kind: "stream" }, readableStreamFromIterable(init), null, null);
	}
	if (typeof init === "function") {
		const iterable = (init as () => unknown)();
		if (iterable !== null && typeof iterable === "object" && Symbol.asyncIterator in iterable) {
			return new BodyInternal({ kind: "stream" }, readableStreamFromIterable(iterable), null, null);
		}
		return new BodyInternal({ kind: "text", text: String(iterable) }, null, TEXT_TYPE, null);
	}
	return new BodyInternal({ kind: "text", text: String(init) }, null, TEXT_TYPE, null);
}

/** A body over `text` with an explicit content type (`Response.json`). */
export function textBody(text: string, type: string | null): BodyInternal {
	return new BodyInternal({ kind: "text", text }, null, type, type);
}

/** A one-chunk byte stream over `bytes` (a copy is enqueued, since enqueueing transfers it). */
function bytesStream(bytes: Uint8Array): ReadableStreamInternal {
	let stream!: ReadableStreamInternal;
	stream = createReadableByteStream(
		() => undefined,
		() => {
			const controller = stream.controller as ByteControllerInternal;
			if (bytes.length > 0) byteControllerEnqueue(controller, bytes.slice());
			byteControllerClose(controller);
			// Closing settles default reads only; a BYOB read still waiting gets its empty view.
			if (controller.pendingPullIntos.length > 0) byteControllerRespond(controller, 0);
			return Promise.resolve(undefined);
		},
		() => Promise.resolve(undefined),
		0,
	);
	return stream;
}

/**
 * The `body` of a body whose source a consumer already read: closed, disturbed and locked, as a
 * stream body is after its consumer drained it (Bun's shape), so the bytes cannot be read again.
 */
function consumedStream(): ReadableStreamInternal {
	const stream = bytesStream(new Uint8Array(0));
	byteControllerClose(stream.controller as ByteControllerInternal);
	acquireDefaultReader(stream);
	stream.disturbed = true;
	return stream;
}

/** The body's stream (`Body.body`), created from its source on first use. */
export function bodyStream(body: BodyInternal): ReadableStreamInternal {
	if (body.stream !== null) return body.stream;
	const source = body.source;
	let stream: ReadableStreamInternal;
	if (body.used) stream = consumedStream();
	else if (source.kind === "text") stream = bytesStream(utf8(source.text));
	else if (source.kind === "bytes") stream = bytesStream(source.bytes);
	else if (source.kind === "blob") stream = blobStream(source.blob);
	else if (source.kind === "network") {
		stream = source.openStream();
		body.source = { kind: "stream" };
	} else throw new Error("stream body without a stream");
	body.stream = stream;
	return stream;
}

/** `bodyUsed`: the body's stream was read from, or its source consumed. */
export function isBodyUsed(body: BodyInternal | null): boolean {
	if (body === null) return false;
	return body.used || (body.stream !== null && body.stream.disturbed);
}

function bodyUsedError(): Error {
	return codedError("ERR_BODY_ALREADY_USED", "Body already used", TypeError);
}

/** Whether a consumer may read the body now. */
function unusable(body: BodyInternal): boolean {
	if (body.used) return true;
	const stream = body.stream;
	return stream !== null && (stream.disturbed || stream.reader !== undefined);
}

/**
 * A consumed body: its text, or its bytes, `shared` when they are the immutable storage of the
 * body's source or a blob store (a stream's chunks are copied, since their producer may still
 * hold them).
 */
type Consumed = { text: string } | { bytes: Uint8Array; shared: boolean };

/** Reads the whole body once: a string when it is text, else its bytes (read-only when shared). */
function consumeBody(body: BodyInternal | null): Promise<Consumed> {
	if (body === null) return Promise.resolve({ bytes: new Uint8Array(0), shared: false });
	if (unusable(body)) return Promise.reject(bodyUsedError());
	const stream = body.stream;
	if (stream !== null) {
		return readAllChunks(stream, true).then(({ chunks, size, text }) =>
			text !== null ? { text } : { bytes: concatBytes(chunks, size), shared: false },
		);
	}
	body.used = true;
	const source = body.source;
	if (source.kind === "text") return Promise.resolve({ text: source.text });
	if (source.kind === "bytes") return Promise.resolve({ bytes: source.bytes, shared: true });
	if (source.kind === "blob") return blobBytes(source.blob).then((bytes) => ({ bytes, shared: true }));
	if (source.kind === "network") {
		body.source = { kind: "stream" }; // Do not retain the exchange after this one-shot read.
		return source.read();
	}
	return Promise.reject(new Error("stream body without a stream"));
}

function asText(consumed: Consumed): string {
	return "text" in consumed ? consumed.text : decodeUtf8(consumed.bytes);
}

/** Owned bytes of a consumed body (shared sources and blob stores are copied). */
function asOwnedBytes(consumed: Consumed): Uint8Array {
	if ("text" in consumed) return utf8(consumed.text);
	return consumed.shared ? consumed.bytes.slice() : consumed.bytes;
}

export function bodyText(body: BodyInternal | null): Promise<string> {
	return consumeBody(body).then(asText);
}

export function bodyJson(body: BodyInternal | null): Promise<unknown> {
	return consumeBody(body).then((consumed) => JSON.parse(asText(consumed)));
}

export function bodyBytes(body: BodyInternal | null): Promise<Uint8Array> {
	return consumeBody(body).then(asOwnedBytes);
}

export function bodyArrayBuffer(body: BodyInternal | null): Promise<ArrayBuffer> {
	return bodyBytes(body).then(exactBuffer);
}

/** The MIME type a consumer sees: the headers' `content-type`, else the body's own type. */
export function bodyMimeType(body: BodyInternal | null, headers: HeaderList): string {
	const header = headers.get("content-type");
	if (header !== null) return header;
	return body?.type ?? "";
}

export function bodyBlob(body: BodyInternal | null, headers: HeaderList): Promise<Blob> {
	const type = bodyMimeType(body, headers);
	return consumeBody(body).then((consumed) => createBlob(asOwnedBytes(consumed), type));
}

export function bodyFormData(body: BodyInternal | null, headers: HeaderList): Promise<unknown> {
	const type = bodyMimeType(body, headers);
	return consumeBody(body).then((consumed) => parseFormDataBody("text" in consumed ? utf8(consumed.text) : consumed.bytes, type, false));
}

/** Bun's `textStream()`: the body's stream decoded as UTF-8 text. */
export function bodyTextStream(body: BodyInternal | null): ReadableStreamInternal {
	if (body !== null && unusable(body)) throw bodyUsedError();
	const stream = body === null ? bytesStream(new Uint8Array(0)) : bodyStream(body);
	return textDecoderTransform(stream);
}

/** `clone a body`: a second body over the same source, or a tee of its stream. */
export function cloneBody(body: BodyInternal | null): BodyInternal | null {
	if (body === null) return null;
	if (unusable(body)) throw codedError("ERR_BODY_ALREADY_USED", "Body is disturbed or locked", TypeError);
	if (body.stream === null && body.source.kind !== "network") return new BodyInternal(body.source, null, body.type, body.headerType);
	const [first, second] = readableStreamTee(bodyStream(body), false);
	body.stream = first;
	return new BodyInternal({ kind: "stream" }, second, body.type, body.headerType);
}

/** The objects that own a body (`Response`, `Request`) register how to find it. */
const bodyOwners: ((value: unknown) => BodyInternal | null | undefined)[] = [];

export function registerBodyOwner(find: (value: unknown) => BodyInternal | null | undefined): void {
	ArrayPrototypePush(bodyOwners, find);
}

/**
 * The bytes of a Blob/File whose stores are all in memory, or of a Response/Request body that
 * is neither a stream nor used, without consuming it (Bun.spawn's stdin, spawnSync); otherwise
 * `undefined`. The result may be shared storage: callers must not write to it.
 */
export function syncBytesOf(value: unknown): Uint8Array | undefined {
	const blob = blobInternal(value);
	if (blob !== undefined) return blobBytesSync(blob) ?? undefined;
	for (const find of bodyOwners) {
		const body = find(value);
		if (body === undefined) continue;
		if (body === null) return new Uint8Array(0);
		if (body.stream !== null || body.used) return undefined;
		const source = body.source;
		if (source.kind === "text") return utf8(source.text);
		if (source.kind === "bytes") return source.bytes;
		if (source.kind === "blob") return blobBytesSync(source.blob) ?? undefined;
		return undefined;
	}
	return undefined;
}

// What modules that load this one on first use (`natives.builtin`) read.
export default { isBodyUsed, registerImageBodyEncoder, syncBytesOf };
