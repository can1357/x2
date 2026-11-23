// internal:webstreams/readable — WHATWG Streams' readable side: `ReadableStream` (default,
// byte and Bun's `type: "direct"` sources), its default and BYOB readers, both controllers and
// `ReadableStreamBYOBRequest`, with `tee`, `pipeTo`/`pipeThrough`, async iteration and
// `ReadableStream.from`, and Bun's consumers (`text`, `json`, `bytes`, `blob`, `readMany`).
//
// Each public object keeps one private slot pointing at its internal record; the spec's
// abstract operations work on the records, so the classes stay thin and the operations are
// shared with the writable and transform halves, `Response` and `node:stream/web`.

import { codedError } from "internal:errors";
import { inspect } from "internal:util/inspect";
import {
	type Dynamic,
	type Deferred,
	Queue,
	SizedQueue,
	concatBytes,
	decodeUtf8,
	deferred,
	defineInspect,
	illegalConstructor,
	invalidArgType,
	invalidState,
	invalidThis,
	isAnyArrayBuffer,
	markHandled,
	promiseCall,
	rejected,
	setName,
	uponPromise,
	utf8,
	viewBytes,
	webidl,
	wrongReceiver,
} from "internal:webstreams/util";
import {
	type WritableStreamInternal,
	acquireWritableStreamDefaultWriter,
	isWritableStreamLocked,
	writableInternal,
	writableStreamAbort,
	writableStreamCloseQueuedOrInFlight,
	writableStreamDefaultWriterCloseWithErrorPropagation,
	writableStreamDefaultWriterRelease,
	writableStreamDefaultWriterWrite,
	type WriterInternal,
} from "internal:webstreams/writable";
import { extractHighWaterMark, extractSizeAlgorithm, type SizeAlgorithm } from "internal:webstreams/strategies";

/** Passed as the first constructor argument by the runtime's own factories. */
const CREATE = Symbol("create");

// ---------------------------------------------------------------------------------------
// Internal records.
// ---------------------------------------------------------------------------------------

type ReadRequest = {
	chunk(value: unknown): void;
	close(): void;
	error(reason: unknown): void;
};

type ReadIntoRequest = {
	chunk(view: ArrayBufferView): void;
	close(view: ArrayBufferView | undefined): void;
	error(reason: unknown): void;
};

export class ReadableStreamInternal {
	state: "readable" | "closed" | "errored" = "readable";
	reader: DefaultReaderInternal | BYOBReaderInternal | undefined = undefined;
	storedError: unknown = undefined;
	disturbed = false;
	controller!: DefaultControllerInternal | ByteControllerInternal;
	object!: ReadableStream;
	/** Bun's `type: "direct"` source, when the stream has one. */
	direct: DirectSource | undefined = undefined;
}

class ReaderBase {
	stream: ReadableStreamInternal | undefined = undefined;
	closed: Deferred<undefined> = deferred<undefined>();
}

export class DefaultReaderInternal extends ReaderBase {
	readonly byob = false;
	readRequests = new Queue<ReadRequest>();
	object!: ReadableStreamDefaultReader;
}

export class BYOBReaderInternal extends ReaderBase {
	readonly byob = true;
	readIntoRequests = new Queue<ReadIntoRequest>();
	object!: ReadableStreamBYOBReader;
}

export class DefaultControllerInternal {
	readonly byte = false;
	stream!: ReadableStreamInternal;
	queue = new SizedQueue();
	started = false;
	closeRequested = false;
	pullAgain = false;
	pulling = false;
	strategySize: SizeAlgorithm | undefined = undefined;
	strategyHWM = 1;
	pullAlgorithm: (() => Promise<unknown>) | undefined = undefined;
	cancelAlgorithm: ((reason: unknown) => Promise<unknown>) | undefined = undefined;
	object!: ReadableStreamDefaultController;
}

type ByteQueueEntry = { buffer: ArrayBuffer; byteOffset: number; byteLength: number };

type PullIntoDescriptor = {
	buffer: ArrayBuffer;
	bufferByteLength: number;
	byteOffset: number;
	byteLength: number;
	bytesFilled: number;
	minimumFill: number;
	elementSize: number;
	viewConstructor: Dynamic;
	readerType: "default" | "byob" | "none";
};

export class ByteControllerInternal {
	readonly byte = true;
	stream!: ReadableStreamInternal;
	queue = new Queue<ByteQueueEntry>();
	queueTotalSize = 0;
	started = false;
	closeRequested = false;
	pullAgain = false;
	pulling = false;
	strategyHWM = 0;
	autoAllocateChunkSize: number | undefined = undefined;
	byobRequest: ReadableStreamBYOBRequest | null = null;
	pendingPullIntos = new Queue<PullIntoDescriptor>();
	pullAlgorithm: (() => Promise<unknown>) | undefined = undefined;
	cancelAlgorithm: ((reason: unknown) => Promise<unknown>) | undefined = undefined;
	object!: ReadableByteStreamController;
}

class BYOBRequestInternal {
	controller: ByteControllerInternal | undefined;
	view: ArrayBufferView | null;
	constructor(controller: ByteControllerInternal, view: ArrayBufferView) {
		this.controller = controller;
		this.view = view;
	}
}

// ---------------------------------------------------------------------------------------
// Brand checks (filled in by the classes' static blocks).
// ---------------------------------------------------------------------------------------

let streamOf: (value: unknown) => ReadableStreamInternal | undefined;
let defaultReaderOf: (value: unknown) => DefaultReaderInternal | undefined;
let byobReaderOf: (value: unknown) => BYOBReaderInternal | undefined;
let defaultControllerOf: (value: unknown) => DefaultControllerInternal | undefined;
let byteControllerOf: (value: unknown) => ByteControllerInternal | undefined;
let byobRequestOf: (value: unknown) => BYOBRequestInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The internal record of a `ReadableStream`, or `undefined` for anything else. */
export function readableInternal(value: unknown): ReadableStreamInternal | undefined {
	return streamOf(value);
}

/** Whether `value` is a `ReadableStream`. */
export function isReadableStream(value: unknown): value is ReadableStream {
	return streamOf(value) !== undefined;
}

// ---------------------------------------------------------------------------------------
// ReadableStream.
// ---------------------------------------------------------------------------------------

export class ReadableStream {
	#s: ReadableStreamInternal;

	static {
		streamOf = (value) => (isObject(value) && #s in value ? value.#s : undefined);
	}

	constructor(underlyingSource: Dynamic = undefined, strategy: Dynamic = undefined) {
		if (underlyingSource === CREATE) {
			this.#s = strategy as ReadableStreamInternal;
			this.#s.object = this;
			return;
		}
		const stream = new ReadableStreamInternal();
		stream.object = this;
		this.#s = stream;
		const source = underlyingSource === undefined ? null : underlyingSource;
		if (source !== null && typeof source !== "object" && typeof source !== "function") {
			throw new TypeError("ReadableStream constructor takes an object as its first argument");
		}
		const init = strategy === undefined ? {} : strategy;
		if (init === null || (typeof init !== "object" && typeof init !== "function")) {
			throw new TypeError("ReadableStream constructor takes an object as its second argument, if any");
		}
		const sourceDict = readUnderlyingSource(source);
		if (sourceDict.type === "bytes") {
			if (init.size !== undefined) {
				throw new RangeError("The queuing strategy of a readable byte stream cannot have a size function");
			}
			const highWaterMark = extractHighWaterMark(init, 0);
			setUpByteControllerFromSource(stream, source, sourceDict, highWaterMark);
		} else if (sourceDict.type === "direct") {
			setUpDirectSource(stream, source, sourceDict);
		} else {
			const size = extractSizeAlgorithm(init);
			const highWaterMark = extractHighWaterMark(init, 1);
			setUpDefaultControllerFromSource(stream, source, sourceDict, highWaterMark, size);
		}
	}

	get locked(): boolean {
		const stream = streamOf(this);
		if (stream === undefined) throw invalidThis("ReadableStream");
		return stream.reader !== undefined;
	}

	cancel(reason: unknown = undefined): Promise<undefined> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "cancel"));
		if (stream.reader !== undefined) return rejected(invalidState("ReadableStream is locked"));
		return readableStreamCancel(stream, reason);
	}

	getReader(options: Dynamic = undefined): ReadableStreamDefaultReader | ReadableStreamBYOBReader {
		const stream = streamOf(this);
		if (stream === undefined) throw wrongReceiver("ReadableStream", "getReader");
		if (options !== undefined && options !== null && typeof options !== "object" && typeof options !== "function") {
			throw invalidArgType("options", "Object", options);
		}
		const mode = options == null ? undefined : options.mode;
		if (mode === undefined) return acquireDefaultReader(stream).object;
		if (`${mode}` !== "byob") {
			throw codedError("ERR_INVALID_ARG_VALUE", `The property 'options.mode' is invalid. Received '${mode}'`, TypeError);
		}
		return acquireBYOBReader(stream).object;
	}

	pipeThrough(transform: Dynamic, options: Dynamic = undefined): ReadableStream {
		const stream = streamOf(this);
		if (stream === undefined) throw wrongReceiver("ReadableStream", "pipeThrough");
		if (!isObject(transform)) throw new TypeError("ReadableStream.prototype.pipeThrough requires a transform stream");
		const readable = transform.readable;
		if (streamOf(readable) === undefined) throw new TypeError("The transform's 'readable' property must be a ReadableStream");
		const writable = writableInternal(transform.writable);
		if (writable === undefined) throw new TypeError("The transform's 'writable' property must be a WritableStream");
		const opts = readPipeOptions(options);
		if (stream.reader !== undefined) throw invalidState("ReadableStream is locked");
		if (isWritableStreamLocked(writable)) throw invalidState("WritableStream is locked");
		const promise = readableStreamPipeTo(stream, writable, opts.preventClose, opts.preventAbort, opts.preventCancel, opts.signal);
		markHandled(promise);
		return readable;
	}

	pipeTo(destination: Dynamic, options: Dynamic = undefined): Promise<undefined> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "pipeTo"));
		const writable = writableInternal(destination);
		if (writable === undefined) return rejected(new TypeError("ReadableStream.prototype.pipeTo requires a WritableStream destination"));
		let opts: PipeOptions;
		try {
			opts = readPipeOptions(options);
		} catch (error) {
			return rejected(error);
		}
		if (stream.reader !== undefined) return rejected(invalidState("The ReadableStream is locked"));
		if (isWritableStreamLocked(writable)) return rejected(invalidState("The WritableStream is locked"));
		return readableStreamPipeTo(stream, writable, opts.preventClose, opts.preventAbort, opts.preventCancel, opts.signal);
	}

	tee(): [ReadableStream, ReadableStream] {
		const stream = streamOf(this);
		if (stream === undefined) throw wrongReceiver("ReadableStream", "tee");
		if (stream.reader !== undefined) throw invalidState("ReadableStream is locked");
		const [a, b] = readableStreamTee(stream, false);
		return [a.object, b.object];
	}

	values(options: Dynamic = undefined): AsyncIterableIterator<unknown> {
		const stream = streamOf(this);
		if (stream === undefined) throw wrongReceiver("ReadableStream", "values");
		const preventCancel = options == null ? false : Boolean(options.preventCancel);
		return createAsyncIterator(stream, preventCancel);
	}

	blob(): Promise<Dynamic> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "blob"));
		return consumeStream(stream, "blob");
	}

	bytes(): Promise<Uint8Array> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "bytes"));
		return consumeStream(stream, "bytes") as Promise<Uint8Array>;
	}

	json(): Promise<unknown> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "json"));
		return consumeStream(stream, "json");
	}

	text(): Promise<string> {
		const stream = streamOf(this);
		if (stream === undefined) return rejected(wrongReceiver("ReadableStream", "text"));
		return consumeStream(stream, "text") as Promise<string>;
	}

	/** Replaced below by `values` itself; declared here so the class has it before the alias is installed. */
	[Symbol.asyncIterator](options: Dynamic = undefined): AsyncIterableIterator<unknown> {
		return this.values(options);
	}

	static from(asyncIterable: unknown): ReadableStream {
		return readableStreamFromIterable(asyncIterable).object;
	}
}

function readUnderlyingSource(source: Dynamic): Dynamic {
	if (source === null) return { type: undefined };
	const start = source.start;
	const pull = source.pull;
	const cancel = source.cancel;
	const typeValue = source.type;
	const auto = source.autoAllocateChunkSize;
	if (start !== undefined && typeof start !== "function") throw new TypeError("The underlying source's 'start' property must be a function");
	if (pull !== undefined && typeof pull !== "function") throw new TypeError("The underlying source's 'pull' property must be a function");
	if (cancel !== undefined && typeof cancel !== "function") throw new TypeError("The underlying source's 'cancel' property must be a function");
	let type: string | undefined;
	if (typeValue !== undefined) {
		type = `${typeValue}`;
		if (type !== "bytes" && type !== "direct") {
			throw new TypeError(`'${type}' is not a valid underlying source 'type'; expected "bytes", "direct", or undefined`);
		}
	}
	let autoAllocateChunkSize: number | undefined;
	if (auto !== undefined) {
		const size = Number(auto);
		if (!Number.isFinite(size) || Math.trunc(size) <= 0 || Math.trunc(size) > Number.MAX_SAFE_INTEGER) {
			throw new TypeError("The underlying source's 'autoAllocateChunkSize' must be a positive integer");
		}
		autoAllocateChunkSize = Math.trunc(size);
	}
	return { start, pull, cancel, type, autoAllocateChunkSize };
}

/** A new `ReadableStream` object around a fresh internal record. */
function newStreamRecord(): ReadableStreamInternal {
	const stream = new ReadableStreamInternal();
	new ReadableStream(CREATE, stream);
	return stream;
}

/**
 * `CreateReadableStream`: a default stream driven by algorithms (the runtime's own sources:
 * transforms, tees, `from`, bodies).
 */
export function createReadableStream(
	startAlgorithm: () => unknown,
	pullAlgorithm: () => Promise<unknown>,
	cancelAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark = 1,
	sizeAlgorithm: SizeAlgorithm | undefined = undefined,
): ReadableStreamInternal {
	const stream = newStreamRecord();
	const controller = new DefaultControllerInternal();
	new ReadableStreamDefaultController(CREATE, controller);
	setUpDefaultController(stream, controller, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, sizeAlgorithm);
	return stream;
}

/** `CreateReadableByteStream`. */
export function createReadableByteStream(
	startAlgorithm: () => unknown,
	pullAlgorithm: () => Promise<unknown>,
	cancelAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark = 0,
	autoAllocateChunkSize: number | undefined = undefined,
): ReadableStreamInternal {
	const stream = newStreamRecord();
	const controller = new ByteControllerInternal();
	new ReadableByteStreamController(CREATE, controller);
	setUpByteController(stream, controller, startAlgorithm, pullAlgorithm, cancelAlgorithm, highWaterMark, autoAllocateChunkSize);
	return stream;
}

// ---------------------------------------------------------------------------------------
// Stream abstract operations.
// ---------------------------------------------------------------------------------------

export function isReadableStreamLocked(stream: ReadableStreamInternal): boolean {
	return stream.reader !== undefined;
}

export function readableStreamCancel(stream: ReadableStreamInternal, reason: unknown): Promise<undefined> {
	stream.disturbed = true;
	if (stream.state === "closed") return Promise.resolve(undefined);
	if (stream.state === "errored") return Promise.reject(stream.storedError);
	readableStreamClose(stream);
	const reader = stream.reader;
	if (reader !== undefined && reader.byob) {
		const requests = reader.readIntoRequests;
		reader.readIntoRequests = new Queue();
		while (requests.length > 0) requests.shift().close(undefined);
	}
	const controller = stream.controller;
	let sourceCancel: Promise<unknown>;
	if (controller.byte) {
		sourceCancel = byteControllerCancel(controller, reason);
	} else {
		sourceCancel = defaultControllerCancel(controller, reason);
	}
	return sourceCancel.then(() => undefined);
}

export function readableStreamClose(stream: ReadableStreamInternal): void {
	stream.state = "closed";
	const reader = stream.reader;
	if (reader === undefined) return;
	reader.closed.resolve(undefined);
	if (!reader.byob) {
		const requests = reader.readRequests;
		reader.readRequests = new Queue();
		while (requests.length > 0) requests.shift().close();
	}
}

export function readableStreamError(stream: ReadableStreamInternal, error: unknown): void {
	stream.state = "errored";
	stream.storedError = error;
	const reader = stream.reader;
	if (reader === undefined) return;
	reader.closed.reject(error);
	markHandled(reader.closed.promise);
	if (reader.byob) {
		const requests = reader.readIntoRequests;
		reader.readIntoRequests = new Queue();
		while (requests.length > 0) requests.shift().error(error);
	} else {
		const requests = reader.readRequests;
		reader.readRequests = new Queue();
		while (requests.length > 0) requests.shift().error(error);
	}
}

function readableStreamAddReadRequest(stream: ReadableStreamInternal, request: ReadRequest): void {
	(stream.reader as DefaultReaderInternal).readRequests.push(request);
}

function readableStreamAddReadIntoRequest(stream: ReadableStreamInternal, request: ReadIntoRequest): void {
	(stream.reader as BYOBReaderInternal).readIntoRequests.push(request);
}

function readableStreamFulfillReadRequest(stream: ReadableStreamInternal, chunk: unknown, done: boolean): void {
	const reader = stream.reader as DefaultReaderInternal;
	const request = reader.readRequests.shift();
	if (done) request.close();
	else request.chunk(chunk);
}

function readableStreamFulfillReadIntoRequest(stream: ReadableStreamInternal, chunk: ArrayBufferView, done: boolean): void {
	const reader = stream.reader as BYOBReaderInternal;
	const request = reader.readIntoRequests.shift();
	if (done) request.close(chunk);
	else request.chunk(chunk);
}

function readableStreamGetNumReadRequests(stream: ReadableStreamInternal): number {
	const reader = stream.reader;
	return reader === undefined || reader.byob ? 0 : reader.readRequests.length;
}

function readableStreamGetNumReadIntoRequests(stream: ReadableStreamInternal): number {
	const reader = stream.reader;
	return reader === undefined || !reader.byob ? 0 : reader.readIntoRequests.length;
}

function readableStreamHasDefaultReader(stream: ReadableStreamInternal): boolean {
	return stream.reader !== undefined && !stream.reader.byob;
}

function readableStreamHasBYOBReader(stream: ReadableStreamInternal): boolean {
	return stream.reader !== undefined && stream.reader.byob;
}

// ---------------------------------------------------------------------------------------
// Readers.
// ---------------------------------------------------------------------------------------

function readerGenericInitialize(reader: ReaderBase, stream: ReadableStreamInternal): void {
	reader.stream = stream;
	stream.reader = reader as DefaultReaderInternal | BYOBReaderInternal;
	if (stream.state === "readable") {
		reader.closed = deferred();
	} else if (stream.state === "closed") {
		reader.closed = deferred();
		reader.closed.resolve(undefined);
	} else {
		reader.closed = deferred();
		reader.closed.reject(stream.storedError);
		markHandled(reader.closed.promise);
	}
}

function readerGenericCancel(reader: ReaderBase, reason: unknown): Promise<undefined> {
	return readableStreamCancel(reader.stream as ReadableStreamInternal, reason);
}

function readerGenericRelease(reader: ReaderBase): void {
	const stream = reader.stream as ReadableStreamInternal;
	const error = invalidState("Reader released");
	if (stream.state === "readable") {
		reader.closed.reject(error);
	} else {
		reader.closed = deferred();
		reader.closed.reject(error);
	}
	markHandled(reader.closed.promise);
	const controller = stream.controller;
	if (controller.byte) byteControllerReleaseSteps(controller);
	stream.reader = undefined;
	reader.stream = undefined;
}

export function acquireDefaultReader(stream: ReadableStreamInternal): DefaultReaderInternal {
	const reader = new DefaultReaderInternal();
	new ReadableStreamDefaultReader(CREATE, reader);
	setUpDefaultReader(reader, stream);
	return reader;
}

function setUpDefaultReader(reader: DefaultReaderInternal, stream: ReadableStreamInternal): void {
	if (stream.reader !== undefined) throw invalidState("ReadableStream is locked");
	readerGenericInitialize(reader, stream);
	reader.readRequests = new Queue();
}

function acquireBYOBReader(stream: ReadableStreamInternal): BYOBReaderInternal {
	const reader = new BYOBReaderInternal();
	new ReadableStreamBYOBReader(CREATE, reader);
	setUpBYOBReader(reader, stream);
	return reader;
}

function setUpBYOBReader(reader: BYOBReaderInternal, stream: ReadableStreamInternal): void {
	if (stream.reader !== undefined) throw invalidState("ReadableStream is locked");
	if (!stream.controller.byte) throw new TypeError("A BYOB reader requires a ReadableStream with an underlying byte source");
	readerGenericInitialize(reader, stream);
	reader.readIntoRequests = new Queue();
}

/** `ReadableStreamDefaultReaderRead`. */
export function defaultReaderRead(reader: DefaultReaderInternal, request: ReadRequest): void {
	const stream = reader.stream as ReadableStreamInternal;
	stream.disturbed = true;
	if (stream.state === "closed") request.close();
	else if (stream.state === "errored") request.error(stream.storedError);
	else if (stream.controller.byte) byteControllerPullSteps(stream.controller, request);
	else defaultControllerPullSteps(stream.controller, request);
}

/** A read of one chunk as a promise of an iterator result. */
export function defaultReaderReadPromise(reader: DefaultReaderInternal): Promise<IteratorResult<unknown>> {
	const { promise, resolve, reject } = Promise.withResolvers<IteratorResult<unknown>>();
	defaultReaderRead(reader, {
		chunk: (value) => resolve({ value, done: false }),
		close: () => resolve({ value: undefined, done: true }),
		error: reject,
	});
	return promise;
}

function defaultReaderErrorReadRequests(reader: DefaultReaderInternal, error: unknown): void {
	const requests = reader.readRequests;
	reader.readRequests = new Queue();
	while (requests.length > 0) requests.shift().error(error);
}

export function defaultReaderRelease(reader: DefaultReaderInternal): void {
	readerGenericRelease(reader);
	defaultReaderErrorReadRequests(reader, invalidState("Reader released"));
}

function byobReaderErrorReadIntoRequests(reader: BYOBReaderInternal, error: unknown): void {
	const requests = reader.readIntoRequests;
	reader.readIntoRequests = new Queue();
	while (requests.length > 0) requests.shift().error(error);
}

function byobReaderRelease(reader: BYOBReaderInternal): void {
	readerGenericRelease(reader);
	byobReaderErrorReadIntoRequests(reader, invalidState("Reader released"));
}

function byobReaderRead(reader: BYOBReaderInternal, view: ArrayBufferView, min: number, request: ReadIntoRequest): void {
	const stream = reader.stream as ReadableStreamInternal;
	stream.disturbed = true;
	if (stream.state === "errored") request.error(stream.storedError);
	else byteControllerPullInto(stream.controller as ByteControllerInternal, view, min, request);
}

export class ReadableStreamDefaultReader {
	#r: DefaultReaderInternal;

	static {
		defaultReaderOf = (value) => (isObject(value) && #r in value ? value.#r : undefined);
	}

	constructor(stream: Dynamic) {
		if (stream === CREATE) {
			this.#r = arguments[1] as DefaultReaderInternal;
			this.#r.object = this;
			return;
		}
		const internal = streamOf(stream);
		if (internal === undefined) throw new TypeError("ReadableStreamDefaultReader constructor requires a ReadableStream as its first argument");
		const reader = new DefaultReaderInternal();
		reader.object = this;
		this.#r = reader;
		setUpDefaultReader(reader, internal);
	}

	get closed(): Promise<undefined> {
		const reader = defaultReaderOf(this);
		if (reader === undefined) return rejected(invalidThis("ReadableStreamDefaultReader"));
		return reader.closed.promise;
	}

	cancel(reason: unknown = undefined): Promise<undefined> {
		const reader = defaultReaderOf(this);
		if (reader === undefined) return rejected(wrongReceiver("ReadableStreamDefaultReader", "cancel"));
		if (reader.stream === undefined) return rejected(invalidState("The reader is not attached to a stream"));
		return readerGenericCancel(reader, reason);
	}

	read(): Promise<IteratorResult<unknown>> {
		const reader = defaultReaderOf(this);
		if (reader === undefined) return rejected(wrongReceiver("ReadableStreamDefaultReader", "read"));
		if (reader.stream === undefined) return rejected(invalidState("The reader is not attached to a stream"));
		return defaultReaderReadPromise(reader);
	}

	readMany(): Dynamic {
		const reader = defaultReaderOf(this);
		if (reader === undefined) return rejected(wrongReceiver("ReadableStreamDefaultReader", "readMany"));
		const stream = reader.stream;
		if (stream === undefined) return rejected(invalidState("The reader is not attached to a stream"));
		return readMany(reader, stream);
	}

	releaseLock(): void {
		const reader = defaultReaderOf(this);
		if (reader === undefined) throw wrongReceiver("ReadableStreamDefaultReader", "releaseLock");
		if (reader.stream === undefined) return;
		defaultReaderRelease(reader);
	}
}

/**
 * Bun's `readMany()`: every queued chunk at once (as a plain result object when some are
 * queued), else a promise of the next chunk alone.
 */
function readMany(reader: DefaultReaderInternal, stream: ReadableStreamInternal): Dynamic {
	stream.disturbed = true;
	if (stream.state === "errored") return Promise.reject(stream.storedError);
	if (stream.state === "closed") return Promise.resolve({ value: [], size: 0, done: true });
	const controller = stream.controller;
	if (controller.byte) {
		if (controller.queueTotalSize > 0) {
			const value: Uint8Array[] = [];
			let size = 0;
			while (controller.queue.length > 0) {
				const entry = controller.queue.shift();
				size += entry.byteLength;
				value.push(new Uint8Array(entry.buffer, entry.byteOffset, entry.byteLength));
			}
			controller.queueTotalSize = 0;
			if (controller.closeRequested) {
				byteControllerClearAlgorithms(controller);
				readableStreamClose(stream);
			} else {
				byteControllerCallPullIfNeeded(controller);
			}
			return { value, size, done: false };
		}
	} else if (controller.queue.length > 0) {
		const value: unknown[] = [];
		const size = controller.queue.total;
		while (controller.queue.length > 0) value.push(controller.queue.dequeue());
		controller.queue.reset();
		if (controller.closeRequested) {
			defaultControllerClearAlgorithms(controller);
			readableStreamClose(stream);
		} else {
			defaultControllerCallPullIfNeeded(controller);
		}
		return { value, size, done: false };
	}
	const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
	defaultReaderRead(reader, {
		chunk: (chunk) => resolve({ value: [chunk], size: 0, done: false }),
		close: () => resolve({ value: [], size: 0, done: true }),
		error: reject,
	});
	return promise;
}

export class ReadableStreamBYOBReader {
	#r: BYOBReaderInternal;

	static {
		byobReaderOf = (value) => (isObject(value) && #r in value ? value.#r : undefined);
	}

	constructor(stream: Dynamic) {
		if (stream === CREATE) {
			this.#r = arguments[1] as BYOBReaderInternal;
			this.#r.object = this;
			return;
		}
		const internal = streamOf(stream);
		if (internal === undefined) throw new TypeError("ReadableStreamBYOBReader constructor requires a ReadableStream as its first argument");
		const reader = new BYOBReaderInternal();
		reader.object = this;
		this.#r = reader;
		setUpBYOBReader(reader, internal);
	}

	get closed(): Promise<undefined> {
		const reader = byobReaderOf(this);
		if (reader === undefined) return rejected(invalidThis("ReadableStreamBYOBReader"));
		return reader.closed.promise;
	}

	cancel(reason: unknown = undefined): Promise<undefined> {
		const reader = byobReaderOf(this);
		if (reader === undefined) return rejected(wrongReceiver("ReadableStreamBYOBReader", "cancel"));
		if (reader.stream === undefined) return rejected(invalidState("The reader is not attached to a stream"));
		return readerGenericCancel(reader, reason);
	}

	read(view: Dynamic, options: Dynamic = undefined): Promise<IteratorResult<ArrayBufferView | undefined>> {
		const reader = byobReaderOf(this);
		if (reader === undefined) return rejected(wrongReceiver("ReadableStreamBYOBReader", "read"));
		if (!ArrayBuffer.isView(view)) return rejected(new TypeError("ReadableStreamBYOBReader.prototype.read requires an ArrayBufferView"));
		if (view.byteLength === 0) return rejected(invalidState("The view passed to read() must have a non-zero byteLength"));
		if (view.buffer.byteLength === 0) return rejected(invalidState("The view's buffer must have a non-zero byteLength"));
		if ((view.buffer as Dynamic).detached === true) return rejected(invalidState("The view's buffer has been detached"));
		let min = 1;
		if (options != null && options.min !== undefined) {
			min = Number(options.min);
			if (!Number.isFinite(min) || min <= 0 || Math.trunc(min) !== min) {
				return rejected(new TypeError("options.min must be a positive integer"));
			}
		}
		const length = view instanceof DataView ? view.byteLength : (view as Dynamic).length;
		if (min > length) return rejected(new RangeError("options.min must not be greater than the view's length"));
		if (reader.stream === undefined) return rejected(invalidState("The reader is not attached to a stream"));
		const { promise, resolve, reject } = Promise.withResolvers<IteratorResult<ArrayBufferView | undefined>>();
		byobReaderRead(reader, view, min, {
			chunk: (chunk) => resolve({ value: chunk, done: false }),
			close: (chunk) => resolve({ value: chunk, done: true }),
			error: reject,
		});
		return promise;
	}

	releaseLock(): void {
		const reader = byobReaderOf(this);
		if (reader === undefined) throw wrongReceiver("ReadableStreamBYOBReader", "releaseLock");
		if (reader.stream === undefined) return;
		byobReaderRelease(reader);
	}
}

// ---------------------------------------------------------------------------------------
// ReadableStreamDefaultController.
// ---------------------------------------------------------------------------------------

export class ReadableStreamDefaultController {
	#c: DefaultControllerInternal;

	static {
		defaultControllerOf = (value) => (isObject(value) && #c in value ? value.#c : undefined);
	}

	constructor(token: unknown = undefined) {
		if (token !== CREATE) throw illegalConstructor();
		this.#c = arguments[1] as DefaultControllerInternal;
		this.#c.object = this;
	}

	get desiredSize(): number | null {
		const controller = defaultControllerOf(this);
		if (controller === undefined) throw invalidThis("ReadableStreamDefaultController");
		return defaultControllerGetDesiredSize(controller);
	}

	close(): void {
		const controller = defaultControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableStreamDefaultController", "close");
		if (!defaultControllerCanCloseOrEnqueue(controller)) throw invalidState("Controller is already closed");
		defaultControllerClose(controller);
	}

	enqueue(chunk: unknown = undefined): void {
		const controller = defaultControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableStreamDefaultController", "enqueue");
		if (!defaultControllerCanCloseOrEnqueue(controller)) throw invalidState("Controller is already closed");
		defaultControllerEnqueue(controller, chunk);
	}

	error(error: unknown = undefined): void {
		const controller = defaultControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableStreamDefaultController", "error");
		defaultControllerError(controller, error);
	}
}

function setUpDefaultController(
	stream: ReadableStreamInternal,
	controller: DefaultControllerInternal,
	startAlgorithm: () => unknown,
	pullAlgorithm: () => Promise<unknown>,
	cancelAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark: number,
	sizeAlgorithm: SizeAlgorithm | undefined,
): void {
	controller.stream = stream;
	controller.queue.reset();
	controller.started = false;
	controller.closeRequested = false;
	controller.pullAgain = false;
	controller.pulling = false;
	controller.strategySize = sizeAlgorithm;
	controller.strategyHWM = highWaterMark;
	controller.pullAlgorithm = pullAlgorithm;
	controller.cancelAlgorithm = cancelAlgorithm;
	stream.controller = controller;
	const startResult = startAlgorithm();
	uponPromise(
		Promise.resolve(startResult),
		() => {
			controller.started = true;
			defaultControllerCallPullIfNeeded(controller);
		},
		(reason) => defaultControllerError(controller, reason),
	);
}

function setUpDefaultControllerFromSource(
	stream: ReadableStreamInternal,
	source: Dynamic,
	dict: Dynamic,
	highWaterMark: number,
	sizeAlgorithm: SizeAlgorithm | undefined,
): void {
	const controller = new DefaultControllerInternal();
	new ReadableStreamDefaultController(CREATE, controller);
	const start = dict.start;
	const pull = dict.pull;
	const cancel = dict.cancel;
	setUpDefaultController(
		stream,
		controller,
		() => (start === undefined ? undefined : start.call(source, controller.object)),
		() => promiseCall(pull, source, controller.object),
		(reason) => promiseCall(cancel, source, reason),
		highWaterMark,
		sizeAlgorithm,
	);
}

function defaultControllerCallPullIfNeeded(controller: DefaultControllerInternal): void {
	if (!defaultControllerShouldCallPull(controller)) return;
	if (controller.pulling) {
		controller.pullAgain = true;
		return;
	}
	controller.pulling = true;
	uponPromise(
		(controller.pullAlgorithm as () => Promise<unknown>)(),
		() => {
			controller.pulling = false;
			if (controller.pullAgain) {
				controller.pullAgain = false;
				defaultControllerCallPullIfNeeded(controller);
			}
		},
		(reason) => defaultControllerError(controller, reason),
	);
}

function defaultControllerShouldCallPull(controller: DefaultControllerInternal): boolean {
	const stream = controller.stream;
	if (!defaultControllerCanCloseOrEnqueue(controller)) return false;
	if (!controller.started) return false;
	if (isReadableStreamLocked(stream) && readableStreamGetNumReadRequests(stream) > 0) return true;
	const desiredSize = defaultControllerGetDesiredSize(controller) as number;
	return desiredSize > 0;
}

function defaultControllerClearAlgorithms(controller: DefaultControllerInternal): void {
	controller.pullAlgorithm = undefined;
	controller.cancelAlgorithm = undefined;
	controller.strategySize = undefined;
}

export function defaultControllerClose(controller: DefaultControllerInternal): void {
	if (!defaultControllerCanCloseOrEnqueue(controller)) return;
	const stream = controller.stream;
	controller.closeRequested = true;
	if (controller.queue.length === 0) {
		defaultControllerClearAlgorithms(controller);
		readableStreamClose(stream);
	}
}

export function defaultControllerEnqueue(controller: DefaultControllerInternal, chunk: unknown): void {
	if (!defaultControllerCanCloseOrEnqueue(controller)) return;
	const stream = controller.stream;
	if (isReadableStreamLocked(stream) && readableStreamGetNumReadRequests(stream) > 0) {
		readableStreamFulfillReadRequest(stream, chunk, false);
	} else {
		let size = 1;
		const sizeAlgorithm = controller.strategySize;
		if (sizeAlgorithm !== undefined) {
			try {
				size = sizeAlgorithm(chunk);
			} catch (error) {
				defaultControllerError(controller, error);
				throw error;
			}
		}
		try {
			controller.queue.enqueue(chunk, size);
		} catch (error) {
			defaultControllerError(controller, error);
			throw error;
		}
	}
	defaultControllerCallPullIfNeeded(controller);
}

export function defaultControllerError(controller: DefaultControllerInternal, error: unknown): void {
	const stream = controller.stream;
	if (stream.state !== "readable") return;
	controller.queue.reset();
	defaultControllerClearAlgorithms(controller);
	readableStreamError(stream, error);
}

export function defaultControllerGetDesiredSize(controller: DefaultControllerInternal): number | null {
	const state = controller.stream.state;
	if (state === "errored") return null;
	if (state === "closed") return 0;
	return controller.strategyHWM - controller.queue.total;
}

export function defaultControllerHasBackpressure(controller: DefaultControllerInternal): boolean {
	return !defaultControllerShouldCallPull(controller);
}

export function defaultControllerCanCloseOrEnqueue(controller: DefaultControllerInternal): boolean {
	return !controller.closeRequested && controller.stream.state === "readable";
}

function defaultControllerCancel(controller: DefaultControllerInternal, reason: unknown): Promise<unknown> {
	controller.queue.reset();
	const cancel = controller.cancelAlgorithm;
	defaultControllerClearAlgorithms(controller);
	return cancel === undefined ? Promise.resolve(undefined) : cancel(reason);
}

function defaultControllerPullSteps(controller: DefaultControllerInternal, request: ReadRequest): void {
	const stream = controller.stream;
	if (controller.queue.length > 0) {
		const chunk = controller.queue.dequeue();
		if (controller.closeRequested && controller.queue.length === 0) {
			defaultControllerClearAlgorithms(controller);
			readableStreamClose(stream);
		} else {
			defaultControllerCallPullIfNeeded(controller);
		}
		request.chunk(chunk);
	} else {
		readableStreamAddReadRequest(stream, request);
		defaultControllerCallPullIfNeeded(controller);
	}
}

// ---------------------------------------------------------------------------------------
// ReadableByteStreamController and ReadableStreamBYOBRequest.
// ---------------------------------------------------------------------------------------

export class ReadableStreamBYOBRequest {
	#q: BYOBRequestInternal;

	static {
		byobRequestOf = (value) => (isObject(value) && #q in value ? value.#q : undefined);
	}

	constructor(token: unknown = undefined) {
		if (token !== CREATE) throw illegalConstructor();
		this.#q = arguments[1] as BYOBRequestInternal;
	}

	get view(): ArrayBufferView | null {
		const request = byobRequestOf(this);
		if (request === undefined) throw invalidThis("ReadableStreamBYOBRequest");
		return request.view;
	}

	respond(bytesWritten: unknown): void {
		const request = byobRequestOf(this);
		if (request === undefined) throw wrongReceiver("ReadableStreamBYOBRequest", "respond");
		const written = toUnsignedLongLong(bytesWritten, "bytesWritten");
		if (request.controller === undefined) throw invalidState("This BYOB request has been invalidated");
		const view = request.view as ArrayBufferView;
		if ((view.buffer as Dynamic).detached === true) throw invalidState("The BYOB request's buffer has been detached");
		byteControllerRespond(request.controller, written);
	}

	respondWithNewView(view: unknown): void {
		const request = byobRequestOf(this);
		if (request === undefined) throw wrongReceiver("ReadableStreamBYOBRequest", "respondWithNewView");
		if (!ArrayBuffer.isView(view)) throw invalidArgType("view", ["Buffer", "TypedArray", "DataView"], view);
		if (request.controller === undefined) throw invalidState("This BYOB request has been invalidated");
		if ((view.buffer as Dynamic).detached === true) throw invalidState("The given view's buffer has been detached");
		byteControllerRespondWithNewView(request.controller, view);
	}
}

function toUnsignedLongLong(value: unknown, name: string): number {
	const number = Number(value);
	if (Number.isNaN(number)) return 0;
	if (!Number.isFinite(number) || number < 0) throw new RangeError(`${name} must be a non-negative number`);
	return Math.trunc(number);
}

export class ReadableByteStreamController {
	#c: ByteControllerInternal;

	static {
		byteControllerOf = (value) => (isObject(value) && #c in value ? value.#c : undefined);
	}

	constructor(token: unknown = undefined) {
		if (token !== CREATE) throw illegalConstructor();
		this.#c = arguments[1] as ByteControllerInternal;
		this.#c.object = this;
	}

	get byobRequest(): ReadableStreamBYOBRequest | null {
		const controller = byteControllerOf(this);
		if (controller === undefined) throw invalidThis("ReadableByteStreamController");
		return byteControllerGetBYOBRequest(controller);
	}

	get desiredSize(): number | null {
		const controller = byteControllerOf(this);
		if (controller === undefined) throw invalidThis("ReadableByteStreamController");
		return byteControllerGetDesiredSize(controller);
	}

	close(): void {
		const controller = byteControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableByteStreamController", "close");
		if (controller.closeRequested) throw invalidState("Controller is already closed");
		if (controller.stream.state !== "readable") throw invalidState("Controller is already closed");
		byteControllerClose(controller);
	}

	enqueue(chunk: unknown): void {
		const controller = byteControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableByteStreamController", "enqueue");
		if (!ArrayBuffer.isView(chunk)) throw invalidArgType("buffer", ["Buffer", "TypedArray", "DataView"], chunk);
		if (chunk.byteLength === 0) throw invalidState("chunk ArrayBuffer is zero-length or detached");
		if (chunk.buffer.byteLength === 0) throw invalidState("chunk's buffer is zero-length or detached");
		if (controller.closeRequested) throw invalidState("Controller is already closed");
		if (controller.stream.state !== "readable") throw invalidState("Controller is already closed");
		byteControllerEnqueue(controller, chunk);
	}

	error(error: unknown = undefined): void {
		const controller = byteControllerOf(this);
		if (controller === undefined) throw wrongReceiver("ReadableByteStreamController", "error");
		byteControllerError(controller, error);
	}
}

/** `TransferArrayBuffer`: a new ArrayBuffer over the same bytes, detaching the old one. */
function transferBuffer(buffer: ArrayBuffer): ArrayBuffer {
	return (buffer as Dynamic).transfer() as ArrayBuffer;
}

function setUpByteController(
	stream: ReadableStreamInternal,
	controller: ByteControllerInternal,
	startAlgorithm: () => unknown,
	pullAlgorithm: () => Promise<unknown>,
	cancelAlgorithm: (reason: unknown) => Promise<unknown>,
	highWaterMark: number,
	autoAllocateChunkSize: number | undefined,
): void {
	controller.stream = stream;
	controller.pullAgain = false;
	controller.pulling = false;
	controller.byobRequest = null;
	controller.queue = new Queue();
	controller.queueTotalSize = 0;
	controller.closeRequested = false;
	controller.started = false;
	controller.strategyHWM = highWaterMark;
	controller.pullAlgorithm = pullAlgorithm;
	controller.cancelAlgorithm = cancelAlgorithm;
	controller.autoAllocateChunkSize = autoAllocateChunkSize;
	controller.pendingPullIntos = new Queue();
	stream.controller = controller;
	const startResult = startAlgorithm();
	uponPromise(
		Promise.resolve(startResult),
		() => {
			controller.started = true;
			byteControllerCallPullIfNeeded(controller);
		},
		(reason) => byteControllerError(controller, reason),
	);
}

function setUpByteControllerFromSource(stream: ReadableStreamInternal, source: Dynamic, dict: Dynamic, highWaterMark: number): void {
	const controller = new ByteControllerInternal();
	new ReadableByteStreamController(CREATE, controller);
	const start = dict.start;
	const pull = dict.pull;
	const cancel = dict.cancel;
	setUpByteController(
		stream,
		controller,
		() => (start === undefined ? undefined : start.call(source, controller.object)),
		() => promiseCall(pull, source, controller.object),
		(reason) => promiseCall(cancel, source, reason),
		highWaterMark,
		dict.autoAllocateChunkSize,
	);
}

function byteControllerGetBYOBRequest(controller: ByteControllerInternal): ReadableStreamBYOBRequest | null {
	if (controller.byobRequest === null && controller.pendingPullIntos.length > 0) {
		const first = controller.pendingPullIntos.peek();
		const view = new Uint8Array(first.buffer, first.byteOffset + first.bytesFilled, first.byteLength - first.bytesFilled);
		const request = new BYOBRequestInternal(controller, view);
		controller.byobRequest = new ReadableStreamBYOBRequest(CREATE, request);
	}
	return controller.byobRequest;
}

function byteControllerGetDesiredSize(controller: ByteControllerInternal): number | null {
	const state = controller.stream.state;
	if (state === "errored") return null;
	if (state === "closed") return 0;
	return controller.strategyHWM - controller.queueTotalSize;
}

export function byteControllerCallPullIfNeeded(controller: ByteControllerInternal): void {
	if (!byteControllerShouldCallPull(controller)) return;
	if (controller.pulling) {
		controller.pullAgain = true;
		return;
	}
	controller.pulling = true;
	uponPromise(
		(controller.pullAlgorithm as () => Promise<unknown>)(),
		() => {
			controller.pulling = false;
			if (controller.pullAgain) {
				controller.pullAgain = false;
				byteControllerCallPullIfNeeded(controller);
			}
		},
		(reason) => byteControllerError(controller, reason),
	);
}

function byteControllerShouldCallPull(controller: ByteControllerInternal): boolean {
	const stream = controller.stream;
	if (stream.state !== "readable") return false;
	if (controller.closeRequested) return false;
	if (!controller.started) return false;
	if (readableStreamHasDefaultReader(stream) && readableStreamGetNumReadRequests(stream) > 0) return true;
	if (readableStreamHasBYOBReader(stream) && readableStreamGetNumReadIntoRequests(stream) > 0) return true;
	return (byteControllerGetDesiredSize(controller) as number) > 0;
}

function byteControllerClearAlgorithms(controller: ByteControllerInternal): void {
	controller.pullAlgorithm = undefined;
	controller.cancelAlgorithm = undefined;
}

function byteControllerClearPendingPullIntos(controller: ByteControllerInternal): void {
	byteControllerInvalidateBYOBRequest(controller);
	controller.pendingPullIntos = new Queue();
}

function byteControllerInvalidateBYOBRequest(controller: ByteControllerInternal): void {
	const request = controller.byobRequest;
	if (request === null) return;
	const internal = byobRequestOf(request) as BYOBRequestInternal;
	internal.controller = undefined;
	internal.view = null;
	controller.byobRequest = null;
}

export function byteControllerClose(controller: ByteControllerInternal): void {
	const stream = controller.stream;
	if (controller.closeRequested || stream.state !== "readable") return;
	if (controller.queueTotalSize > 0) {
		controller.closeRequested = true;
		return;
	}
	if (controller.pendingPullIntos.length > 0) {
		const first = controller.pendingPullIntos.peek();
		if (first.bytesFilled % first.elementSize !== 0) {
			const error = new TypeError("Insufficient bytes to fill elements in the given buffer");
			byteControllerError(controller, error);
			throw error;
		}
	}
	byteControllerClearAlgorithms(controller);
	readableStreamClose(stream);
}

export function byteControllerEnqueue(controller: ByteControllerInternal, chunk: ArrayBufferView): void {
	const stream = controller.stream;
	if (controller.closeRequested || stream.state !== "readable") return;
	const buffer = chunk.buffer as ArrayBuffer;
	const byteOffset = chunk.byteOffset;
	const byteLength = chunk.byteLength;
	if ((buffer as Dynamic).detached === true) throw invalidState("chunk's buffer is detached");
	const transferred = transferBuffer(buffer);
	if (controller.pendingPullIntos.length > 0) {
		const first = controller.pendingPullIntos.peek();
		if ((first.buffer as Dynamic).detached === true) throw invalidState("The BYOB request's buffer has been detached");
		byteControllerInvalidateBYOBRequest(controller);
		first.buffer = transferBuffer(first.buffer);
		if (first.readerType === "none") byteControllerEnqueueDetachedPullIntoToQueue(controller, first);
	}
	if (readableStreamHasDefaultReader(stream)) {
		byteControllerProcessReadRequestsUsingQueue(controller);
		if (readableStreamGetNumReadRequests(stream) === 0) {
			byteControllerEnqueueChunkToQueue(controller, transferred, byteOffset, byteLength);
		} else {
			if (controller.pendingPullIntos.length > 0) byteControllerShiftPendingPullInto(controller);
			const view = new Uint8Array(transferred, byteOffset, byteLength);
			readableStreamFulfillReadRequest(stream, view, false);
		}
	} else if (readableStreamHasBYOBReader(stream)) {
		byteControllerEnqueueChunkToQueue(controller, transferred, byteOffset, byteLength);
		byteControllerProcessPullIntoDescriptorsUsingQueue(controller);
	} else {
		byteControllerEnqueueChunkToQueue(controller, transferred, byteOffset, byteLength);
	}
	byteControllerCallPullIfNeeded(controller);
}

function byteControllerEnqueueChunkToQueue(controller: ByteControllerInternal, buffer: ArrayBuffer, byteOffset: number, byteLength: number): void {
	controller.queue.push({ buffer, byteOffset, byteLength });
	controller.queueTotalSize += byteLength;
}

function byteControllerEnqueueClonedChunkToQueue(controller: ByteControllerInternal, buffer: ArrayBuffer, byteOffset: number, byteLength: number): void {
	let clone: ArrayBuffer;
	try {
		clone = buffer.slice(byteOffset, byteOffset + byteLength);
	} catch (error) {
		byteControllerError(controller, error);
		throw error;
	}
	byteControllerEnqueueChunkToQueue(controller, clone, 0, byteLength);
}

function byteControllerEnqueueDetachedPullIntoToQueue(controller: ByteControllerInternal, descriptor: PullIntoDescriptor): void {
	if (descriptor.bytesFilled > 0) {
		byteControllerEnqueueClonedChunkToQueue(controller, descriptor.buffer, descriptor.byteOffset, descriptor.bytesFilled);
	}
	byteControllerShiftPendingPullInto(controller);
}

export function byteControllerError(controller: ByteControllerInternal, error: unknown): void {
	const stream = controller.stream;
	if (stream.state !== "readable") return;
	byteControllerClearPendingPullIntos(controller);
	controller.queue = new Queue();
	controller.queueTotalSize = 0;
	byteControllerClearAlgorithms(controller);
	readableStreamError(stream, error);
}

function byteControllerFillHeadPullIntoDescriptor(controller: ByteControllerInternal, size: number, descriptor: PullIntoDescriptor): void {
	descriptor.bytesFilled += size;
}

function byteControllerFillPullIntoDescriptorFromQueue(controller: ByteControllerInternal, descriptor: PullIntoDescriptor): boolean {
	const maxBytesToCopy = Math.min(controller.queueTotalSize, descriptor.byteLength - descriptor.bytesFilled);
	const maxBytesFilled = descriptor.bytesFilled + maxBytesToCopy;
	let totalBytesToCopyRemaining = maxBytesToCopy;
	let ready = false;
	const remainderBytes = maxBytesFilled % descriptor.elementSize;
	const maxAlignedBytes = maxBytesFilled - remainderBytes;
	if (maxAlignedBytes >= descriptor.minimumFill) {
		totalBytesToCopyRemaining = maxAlignedBytes - descriptor.bytesFilled;
		ready = true;
	}
	const queue = controller.queue;
	while (totalBytesToCopyRemaining > 0) {
		const head = queue.peek();
		const bytesToCopy = Math.min(totalBytesToCopyRemaining, head.byteLength);
		const destStart = descriptor.byteOffset + descriptor.bytesFilled;
		new Uint8Array(descriptor.buffer, destStart, bytesToCopy).set(new Uint8Array(head.buffer, head.byteOffset, bytesToCopy));
		if (head.byteLength === bytesToCopy) {
			queue.shift();
		} else {
			head.byteOffset += bytesToCopy;
			head.byteLength -= bytesToCopy;
		}
		controller.queueTotalSize -= bytesToCopy;
		byteControllerFillHeadPullIntoDescriptor(controller, bytesToCopy, descriptor);
		totalBytesToCopyRemaining -= bytesToCopy;
	}
	return ready;
}

function byteControllerFillReadRequestFromQueue(controller: ByteControllerInternal, request: ReadRequest): void {
	const entry = controller.queue.shift();
	controller.queueTotalSize -= entry.byteLength;
	byteControllerHandleQueueDrain(controller);
	request.chunk(new Uint8Array(entry.buffer, entry.byteOffset, entry.byteLength));
}

function byteControllerHandleQueueDrain(controller: ByteControllerInternal): void {
	if (controller.queueTotalSize === 0 && controller.closeRequested) {
		byteControllerClearAlgorithms(controller);
		readableStreamClose(controller.stream);
	} else {
		byteControllerCallPullIfNeeded(controller);
	}
}

function byteControllerProcessPullIntoDescriptorsUsingQueue(controller: ByteControllerInternal): void {
	while (controller.pendingPullIntos.length > 0) {
		if (controller.queueTotalSize === 0) return;
		const descriptor = controller.pendingPullIntos.peek();
		if (byteControllerFillPullIntoDescriptorFromQueue(controller, descriptor)) {
			byteControllerShiftPendingPullInto(controller);
			byteControllerCommitPullIntoDescriptor(controller.stream, descriptor);
		}
	}
}

function byteControllerProcessReadRequestsUsingQueue(controller: ByteControllerInternal): void {
	const reader = controller.stream.reader as DefaultReaderInternal;
	while (reader.readRequests.length > 0) {
		if (controller.queueTotalSize === 0) return;
		const request = reader.readRequests.shift();
		byteControllerFillReadRequestFromQueue(controller, request);
	}
}

function elementSizeOf(view: ArrayBufferView): number {
	return view instanceof DataView ? 1 : ((view as Dynamic).BYTES_PER_ELEMENT as number);
}

function byteControllerPullInto(controller: ByteControllerInternal, view: ArrayBufferView, min: number, request: ReadIntoRequest): void {
	const stream = controller.stream;
	const elementSize = elementSizeOf(view);
	const ctor: Dynamic = view instanceof DataView ? DataView : view.constructor;
	const minimumFill = min * elementSize;
	const byteOffset = view.byteOffset;
	const byteLength = view.byteLength;
	let buffer: ArrayBuffer;
	try {
		buffer = transferBuffer(view.buffer as ArrayBuffer);
	} catch (error) {
		request.error(error);
		return;
	}
	const descriptor: PullIntoDescriptor = {
		buffer,
		bufferByteLength: buffer.byteLength,
		byteOffset,
		byteLength,
		bytesFilled: 0,
		minimumFill,
		elementSize,
		viewConstructor: ctor,
		readerType: "byob",
	};
	if (controller.pendingPullIntos.length > 0) {
		controller.pendingPullIntos.push(descriptor);
		readableStreamAddReadIntoRequest(stream, request);
		return;
	}
	if (stream.state === "closed") {
		const empty = new ctor(descriptor.buffer, descriptor.byteOffset, 0);
		request.close(empty);
		return;
	}
	if (controller.queueTotalSize > 0) {
		if (byteControllerFillPullIntoDescriptorFromQueue(controller, descriptor)) {
			const filled = byteControllerConvertPullIntoDescriptor(descriptor);
			byteControllerHandleQueueDrain(controller);
			request.chunk(filled);
			return;
		}
		if (controller.closeRequested) {
			const error = new TypeError("Insufficient bytes to fill elements in the given buffer");
			byteControllerError(controller, error);
			request.error(error);
			return;
		}
	}
	controller.pendingPullIntos.push(descriptor);
	readableStreamAddReadIntoRequest(stream, request);
	byteControllerCallPullIfNeeded(controller);
}

function byteControllerConvertPullIntoDescriptor(descriptor: PullIntoDescriptor): ArrayBufferView {
	const bytesFilled = descriptor.bytesFilled;
	const elementSize = descriptor.elementSize;
	const buffer = transferBuffer(descriptor.buffer);
	return new descriptor.viewConstructor(buffer, descriptor.byteOffset, bytesFilled / elementSize);
}

function byteControllerCommitPullIntoDescriptor(stream: ReadableStreamInternal, descriptor: PullIntoDescriptor): void {
	let done = false;
	if (stream.state === "closed") done = true;
	const filled = byteControllerConvertPullIntoDescriptor(descriptor);
	if (descriptor.readerType === "default") {
		readableStreamFulfillReadRequest(stream, filled, done);
	} else {
		readableStreamFulfillReadIntoRequest(stream, filled, done);
	}
}

function byteControllerRespond(controller: ByteControllerInternal, bytesWritten: number): void {
	const first = controller.pendingPullIntos.peek();
	const state = controller.stream.state;
	if (state === "closed") {
		if (bytesWritten !== 0) throw new TypeError("bytesWritten must be 0 when calling respond() on a closed stream");
	} else {
		if (bytesWritten === 0) throw new TypeError("bytesWritten must be greater than 0 when calling respond() on a readable stream");
		if (first.bytesFilled + bytesWritten > first.byteLength) throw new RangeError("bytesWritten out of range");
	}
	first.buffer = transferBuffer(first.buffer);
	byteControllerRespondInternal(controller, bytesWritten);
}

function byteControllerRespondInClosedState(controller: ByteControllerInternal, first: PullIntoDescriptor): void {
	if (first.readerType === "none") byteControllerShiftPendingPullInto(controller);
	const stream = controller.stream;
	if (readableStreamHasBYOBReader(stream)) {
		while (readableStreamGetNumReadIntoRequests(stream) > 0) {
			const descriptor = byteControllerShiftPendingPullInto(controller);
			byteControllerCommitPullIntoDescriptor(stream, descriptor);
		}
	}
}

function byteControllerRespondInReadableState(controller: ByteControllerInternal, bytesWritten: number, descriptor: PullIntoDescriptor): void {
	byteControllerFillHeadPullIntoDescriptor(controller, bytesWritten, descriptor);
	if (descriptor.readerType === "none") {
		byteControllerEnqueueDetachedPullIntoToQueue(controller, descriptor);
		byteControllerProcessPullIntoDescriptorsUsingQueue(controller);
		return;
	}
	if (descriptor.bytesFilled < descriptor.minimumFill) return;
	byteControllerShiftPendingPullInto(controller);
	const remainderSize = descriptor.bytesFilled % descriptor.elementSize;
	if (remainderSize > 0) {
		const end = descriptor.byteOffset + descriptor.bytesFilled;
		byteControllerEnqueueClonedChunkToQueue(controller, descriptor.buffer, end - remainderSize, remainderSize);
	}
	descriptor.bytesFilled -= remainderSize;
	byteControllerCommitPullIntoDescriptor(controller.stream, descriptor);
	byteControllerProcessPullIntoDescriptorsUsingQueue(controller);
}

function byteControllerRespondInternal(controller: ByteControllerInternal, bytesWritten: number): void {
	const first = controller.pendingPullIntos.peek();
	byteControllerInvalidateBYOBRequest(controller);
	if (controller.stream.state === "closed") {
		byteControllerRespondInClosedState(controller, first);
	} else {
		byteControllerRespondInReadableState(controller, bytesWritten, first);
	}
	byteControllerCallPullIfNeeded(controller);
}

function byteControllerRespondWithNewView(controller: ByteControllerInternal, view: ArrayBufferView): void {
	const first = controller.pendingPullIntos.peek();
	const state = controller.stream.state;
	if (state === "closed") {
		if (view.byteLength !== 0) throw new TypeError("The view's length must be 0 when calling respondWithNewView() on a closed stream");
	} else if (view.byteLength === 0) {
		throw new TypeError("The view's length must be greater than 0 when calling respondWithNewView() on a readable stream");
	}
	if (first.byteOffset + first.bytesFilled !== view.byteOffset) throw new RangeError("The region specified by view does not match byobRequest");
	if (first.bufferByteLength !== view.buffer.byteLength) throw new RangeError("The buffer of view has different capacity than byobRequest");
	if (first.bytesFilled + view.byteLength > first.byteLength) throw new RangeError("The region specified by view is larger than byobRequest");
	const viewByteLength = view.byteLength;
	first.buffer = transferBuffer(view.buffer as ArrayBuffer);
	byteControllerRespondInternal(controller, viewByteLength);
}

function byteControllerShiftPendingPullInto(controller: ByteControllerInternal): PullIntoDescriptor {
	return controller.pendingPullIntos.shift();
}

function byteControllerCancel(controller: ByteControllerInternal, reason: unknown): Promise<unknown> {
	byteControllerClearPendingPullIntos(controller);
	controller.queue = new Queue();
	controller.queueTotalSize = 0;
	const cancel = controller.cancelAlgorithm;
	byteControllerClearAlgorithms(controller);
	return cancel === undefined ? Promise.resolve(undefined) : cancel(reason);
}

function byteControllerPullSteps(controller: ByteControllerInternal, request: ReadRequest): void {
	const stream = controller.stream;
	if (controller.queueTotalSize > 0) {
		byteControllerFillReadRequestFromQueue(controller, request);
		return;
	}
	const autoAllocateChunkSize = controller.autoAllocateChunkSize;
	if (autoAllocateChunkSize !== undefined) {
		let buffer: ArrayBuffer;
		try {
			buffer = new ArrayBuffer(autoAllocateChunkSize);
		} catch (error) {
			request.error(error);
			return;
		}
		controller.pendingPullIntos.push({
			buffer,
			bufferByteLength: autoAllocateChunkSize,
			byteOffset: 0,
			byteLength: autoAllocateChunkSize,
			bytesFilled: 0,
			minimumFill: 1,
			elementSize: 1,
			viewConstructor: Uint8Array,
			readerType: "default",
		});
	}
	readableStreamAddReadRequest(stream, request);
	byteControllerCallPullIfNeeded(controller);
}

function byteControllerReleaseSteps(controller: ByteControllerInternal): void {
	if (controller.pendingPullIntos.length > 0) {
		const first = controller.pendingPullIntos.peek();
		first.readerType = "none";
		controller.pendingPullIntos = new Queue();
		controller.pendingPullIntos.push(first);
	}
}

// ---------------------------------------------------------------------------------------
// Bun's direct sources.
// ---------------------------------------------------------------------------------------

/**
 * A `type: "direct"` source. `pull(controller)` receives a sink (`write`, `flush`, `end`,
 * `close`, `error`) instead of a controller: what it writes during one call reaches the reader
 * as one `Uint8Array`, and writes made between calls (from timers or promise reactions) are
 * delivered as they come. A reader pulls again once the previous call returned and its bytes
 * were read; a one-shot consumer (`text()`, `Response`) calls `pull` once and reads until the
 * sink ends, or until an async `pull` settles.
 */
class DirectSource {
	stream: ReadableStreamInternal;
	source: Dynamic;
	pull: Dynamic;
	cancel: Dynamic;
	sink: Dynamic = null;
	pending: Uint8Array[] = [];
	pendingSize = 0;
	/** Whether a `pull` call is running (its writes are batched). */
	inPull = false;
	/** Whether the sink ended (`end()`, `close()` or an error). */
	ended = false;
	/** Resolves the pull algorithm's promise once bytes or the end arrive. */
	waiting: Deferred<undefined> | null = null;
	/** Set by a one-shot consumer: the end of an async `pull` ends the stream. */
	oneShot = false;

	constructor(stream: ReadableStreamInternal, source: Dynamic, pull: Dynamic, cancel: Dynamic) {
		this.stream = stream;
		this.source = source;
		this.pull = pull;
		this.cancel = cancel;
	}

	controller(): DefaultControllerInternal {
		return this.stream.controller as DefaultControllerInternal;
	}

	makeSink(): Dynamic {
		const sink = Object.create(null);
		sink.write = (chunk: unknown) => this.write(chunk);
		sink.end = () => this.end(undefined);
		sink.close = (error: unknown) => this.end(error);
		sink.flush = () => this.flush();
		sink.error = (error: unknown) => this.fail(error);
		return sink;
	}

	write(chunk: unknown): number {
		if (this.ended) return 0;
		let bytes: Uint8Array;
		if (typeof chunk === "string") bytes = utf8(chunk);
		else if (ArrayBuffer.isView(chunk) || isAnyArrayBuffer(chunk)) bytes = viewBytes(chunk).slice();
		else throw new TypeError("Expected text, ArrayBuffer or ArrayBufferView");
		if (bytes.length === 0) return 0;
		this.pending.push(bytes);
		this.pendingSize += bytes.length;
		if (!this.inPull) this.deliver();
		return bytes.length;
	}

	flush(): undefined {
		if (!this.inPull && !this.ended) this.deliver();
		return undefined;
	}

	/** Enqueues what was written since the last delivery as one chunk. */
	deliver(): void {
		if (this.pendingSize > 0) {
			const chunk = concatBytes(this.pending, this.pendingSize, true);
			this.pending = [];
			this.pendingSize = 0;
			const controller = this.controller();
			if (defaultControllerCanCloseOrEnqueue(controller)) defaultControllerEnqueue(controller, chunk);
		}
		this.wake();
	}

	wake(): void {
		const waiting = this.waiting;
		if (waiting !== null) {
			this.waiting = null;
			waiting.resolve(undefined);
		}
	}

	end(error: unknown): undefined {
		if (this.ended) return undefined;
		if (error) {
			this.fail(error);
			return undefined;
		}
		this.ended = true;
		this.deliver();
		defaultControllerClose(this.controller());
		return undefined;
	}

	fail(error: unknown): undefined {
		if (this.ended) return undefined;
		this.ended = true;
		this.pending = [];
		this.pendingSize = 0;
		defaultControllerError(this.controller(), error);
		this.wake();
		return undefined;
	}

	/** The stream's pull algorithm: one call of the source's `pull`. */
	run(): Promise<undefined> {
		if (this.ended || this.pull === undefined) return Promise.resolve(undefined);
		if (this.sink !== null && this.oneShot) return this.wait();
		if (this.sink === null) this.sink = this.makeSink();
		this.inPull = true;
		let result: unknown;
		try {
			result = this.pull.call(this.source, this.sink);
		} catch (error) {
			this.inPull = false;
			this.fail(error);
			return Promise.resolve(undefined);
		}
		if (result !== null && typeof result === "object" && typeof (result as Dynamic).then === "function") {
			return Promise.resolve(result).then(
				() => {
					this.inPull = false;
					if (this.oneShot) this.end(undefined);
					else this.afterPull();
					return this.wait();
				},
				(error) => {
					this.inPull = false;
					this.fail(error);
				},
			);
		}
		this.inPull = false;
		this.afterPull();
		return this.wait();
	}

	afterPull(): void {
		if (this.ended) return;
		if (this.pendingSize > 0) this.deliver();
	}

	/** Resolves now when the call produced something, else when the next bytes or the end arrive. */
	wait(): Promise<undefined> {
		if (this.ended || this.controller().queue.length > 0 || readableStreamGetNumReadRequests(this.stream) === 0) {
			return Promise.resolve(undefined);
		}
		this.waiting = deferred();
		return this.waiting.promise;
	}
}

function setUpDirectSource(stream: ReadableStreamInternal, source: Dynamic, dict: Dynamic): void {
	const direct = new DirectSource(stream, source, dict.pull, dict.cancel);
	stream.direct = direct;
	const controller = new DefaultControllerInternal();
	new ReadableStreamDefaultController(CREATE, controller);
	setUpDefaultController(
		stream,
		controller,
		() => undefined,
		() => direct.run(),
		(reason) => {
			direct.ended = true;
			direct.wake();
			return promiseCall(direct.cancel, source, reason);
		},
		0,
		undefined,
	);
}

// ---------------------------------------------------------------------------------------
// tee.
// ---------------------------------------------------------------------------------------

export function readableStreamTee(stream: ReadableStreamInternal, cloneForBranch2: boolean): [ReadableStreamInternal, ReadableStreamInternal] {
	if (stream.controller.byte) return readableByteStreamTee(stream);
	return readableStreamDefaultTee(stream, cloneForBranch2);
}

function readableStreamDefaultTee(stream: ReadableStreamInternal, cloneForBranch2: boolean): [ReadableStreamInternal, ReadableStreamInternal] {
	const reader = acquireDefaultReader(stream);
	let reading = false;
	let readAgain = false;
	let canceled1 = false;
	let canceled2 = false;
	let reason1: unknown;
	let reason2: unknown;
	let branch1!: ReadableStreamInternal;
	let branch2!: ReadableStreamInternal;
	const cancelPromise = deferred<undefined>();
	const pullAlgorithm = (): Promise<undefined> => {
		if (reading) {
			readAgain = true;
			return Promise.resolve(undefined);
		}
		reading = true;
		defaultReaderRead(reader, {
			chunk(chunk) {
				queueMicrotask(() => {
					readAgain = false;
					const chunk1 = chunk;
					let chunk2 = chunk;
					if (!canceled2 && cloneForBranch2) {
						try {
							chunk2 = structuredClone(chunk);
						} catch (error) {
							defaultControllerError(branch1.controller as DefaultControllerInternal, error);
							defaultControllerError(branch2.controller as DefaultControllerInternal, error);
							cancelPromise.resolve(readableStreamCancel(stream, error) as Dynamic);
							return;
						}
					}
					if (!canceled1) defaultControllerEnqueue(branch1.controller as DefaultControllerInternal, chunk1);
					if (!canceled2) defaultControllerEnqueue(branch2.controller as DefaultControllerInternal, chunk2);
					reading = false;
					if (readAgain) pullAlgorithm();
				});
			},
			close() {
				reading = false;
				if (!canceled1) defaultControllerClose(branch1.controller as DefaultControllerInternal);
				if (!canceled2) defaultControllerClose(branch2.controller as DefaultControllerInternal);
				if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
			},
			error() {
				reading = false;
			},
		});
		return Promise.resolve(undefined);
	};
	const cancel1 = (reason: unknown): Promise<undefined> => {
		canceled1 = true;
		reason1 = reason;
		if (canceled2) cancelPromise.resolve(readableStreamCancel(stream, [reason1, reason2]) as Dynamic);
		return cancelPromise.promise;
	};
	const cancel2 = (reason: unknown): Promise<undefined> => {
		canceled2 = true;
		reason2 = reason;
		if (canceled1) cancelPromise.resolve(readableStreamCancel(stream, [reason1, reason2]) as Dynamic);
		return cancelPromise.promise;
	};
	branch1 = createReadableStream(() => undefined, pullAlgorithm, cancel1);
	branch2 = createReadableStream(() => undefined, pullAlgorithm, cancel2);
	uponPromise(reader.closed.promise, undefined, (error) => {
		defaultControllerError(branch1.controller as DefaultControllerInternal, error);
		defaultControllerError(branch2.controller as DefaultControllerInternal, error);
		if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
	});
	return [branch1, branch2];
}

function readableByteStreamTee(stream: ReadableStreamInternal): [ReadableStreamInternal, ReadableStreamInternal] {
	let reader: DefaultReaderInternal | BYOBReaderInternal = acquireDefaultReader(stream);
	let reading = false;
	let readAgainForBranch1 = false;
	let readAgainForBranch2 = false;
	let canceled1 = false;
	let canceled2 = false;
	let reason1: unknown;
	let reason2: unknown;
	let branch1!: ReadableStreamInternal;
	let branch2!: ReadableStreamInternal;
	const cancelPromise = deferred<undefined>();
	const c1 = (): ByteControllerInternal => branch1.controller as ByteControllerInternal;
	const c2 = (): ByteControllerInternal => branch2.controller as ByteControllerInternal;
	const cloneView = (chunk: ArrayBufferView): Uint8Array => {
		const bytes = viewBytes(chunk);
		return bytes.slice();
	};
	const forwardReaderError = (thisReader: ReaderBase): void => {
		uponPromise(thisReader.closed.promise, undefined, (error) => {
			if (thisReader !== reader) return;
			byteControllerError(c1(), error);
			byteControllerError(c2(), error);
			if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
		});
	};
	const pullWithDefaultReader = (): void => {
		if (reader.byob) {
			byobReaderRelease(reader);
			reader = acquireDefaultReader(stream);
			forwardReaderError(reader);
		}
		defaultReaderRead(reader as DefaultReaderInternal, {
			chunk(chunk) {
				queueMicrotask(() => {
					readAgainForBranch1 = false;
					readAgainForBranch2 = false;
					const chunk1 = chunk as Uint8Array;
					let chunk2 = chunk as Uint8Array;
					if (!canceled1 && !canceled2) {
						try {
							chunk2 = cloneView(chunk1);
						} catch (error) {
							byteControllerError(c1(), error);
							byteControllerError(c2(), error);
							cancelPromise.resolve(readableStreamCancel(stream, error) as Dynamic);
							return;
						}
					}
					if (!canceled1) byteControllerEnqueue(c1(), chunk1);
					if (!canceled2) byteControllerEnqueue(c2(), chunk2);
					reading = false;
					if (readAgainForBranch1) pull1();
					else if (readAgainForBranch2) pull2();
				});
			},
			close() {
				reading = false;
				if (!canceled1) byteControllerClose(c1());
				if (!canceled2) byteControllerClose(c2());
				if (c1().pendingPullIntos.length > 0) byteControllerRespond(c1(), 0);
				if (c2().pendingPullIntos.length > 0) byteControllerRespond(c2(), 0);
				if (!canceled1 || !canceled2) cancelPromise.resolve(undefined);
			},
			error() {
				reading = false;
			},
		});
	};
	const pullWithBYOBReader = (view: ArrayBufferView, forBranch2: boolean): void => {
		if (!reader.byob) {
			defaultReaderRelease(reader);
			reader = acquireBYOBReader(stream);
			forwardReaderError(reader);
		}
		const byobBranch = forBranch2 ? branch2 : branch1;
		const otherBranch = forBranch2 ? branch1 : branch2;
		byobReaderRead(reader as BYOBReaderInternal, view, 1, {
			chunk(chunk) {
				queueMicrotask(() => {
					readAgainForBranch1 = false;
					readAgainForBranch2 = false;
					const byobCanceled = forBranch2 ? canceled2 : canceled1;
					const otherCanceled = forBranch2 ? canceled1 : canceled2;
					if (!otherCanceled) {
						let clone: Uint8Array;
						try {
							clone = cloneView(chunk);
						} catch (error) {
							byteControllerError(byobBranch.controller as ByteControllerInternal, error);
							byteControllerError(otherBranch.controller as ByteControllerInternal, error);
							cancelPromise.resolve(readableStreamCancel(stream, error) as Dynamic);
							return;
						}
						if (!byobCanceled) byteControllerRespondWithNewView(byobBranch.controller as ByteControllerInternal, chunk);
						byteControllerEnqueue(otherBranch.controller as ByteControllerInternal, clone);
					} else if (!byobCanceled) {
						byteControllerRespondWithNewView(byobBranch.controller as ByteControllerInternal, chunk);
					}
					reading = false;
					if (readAgainForBranch1) pull1();
					else if (readAgainForBranch2) pull2();
				});
			},
			close(chunk) {
				reading = false;
				const byobCanceled = forBranch2 ? canceled2 : canceled1;
				const otherCanceled = forBranch2 ? canceled1 : canceled2;
				if (!byobCanceled) byteControllerClose(byobBranch.controller as ByteControllerInternal);
				if (!otherCanceled) byteControllerClose(otherBranch.controller as ByteControllerInternal);
				if (chunk !== undefined) {
					if (!byobCanceled) byteControllerRespondWithNewView(byobBranch.controller as ByteControllerInternal, chunk);
					const other = otherBranch.controller as ByteControllerInternal;
					if (!otherCanceled && other.pendingPullIntos.length > 0) byteControllerRespond(other, 0);
				}
				if (!byobCanceled || !otherCanceled) cancelPromise.resolve(undefined);
			},
			error() {
				reading = false;
			},
		});
	};
	const pull1 = (): Promise<undefined> => {
		if (reading) {
			readAgainForBranch1 = true;
			return Promise.resolve(undefined);
		}
		reading = true;
		const request = byteControllerGetBYOBRequest(c1());
		if (request === null) pullWithDefaultReader();
		else pullWithBYOBReader((byobRequestOf(request) as BYOBRequestInternal).view as ArrayBufferView, false);
		return Promise.resolve(undefined);
	};
	const pull2 = (): Promise<undefined> => {
		if (reading) {
			readAgainForBranch2 = true;
			return Promise.resolve(undefined);
		}
		reading = true;
		const request = byteControllerGetBYOBRequest(c2());
		if (request === null) pullWithDefaultReader();
		else pullWithBYOBReader((byobRequestOf(request) as BYOBRequestInternal).view as ArrayBufferView, true);
		return Promise.resolve(undefined);
	};
	const cancel1 = (reason: unknown): Promise<undefined> => {
		canceled1 = true;
		reason1 = reason;
		if (canceled2) cancelPromise.resolve(readableStreamCancel(stream, [reason1, reason2]) as Dynamic);
		return cancelPromise.promise;
	};
	const cancel2 = (reason: unknown): Promise<undefined> => {
		canceled2 = true;
		reason2 = reason;
		if (canceled1) cancelPromise.resolve(readableStreamCancel(stream, [reason1, reason2]) as Dynamic);
		return cancelPromise.promise;
	};
	branch1 = createReadableByteStream(() => undefined, pull1, cancel1);
	branch2 = createReadableByteStream(() => undefined, pull2, cancel2);
	forwardReaderError(reader);
	return [branch1, branch2];
}

// ---------------------------------------------------------------------------------------
// pipeTo.
// ---------------------------------------------------------------------------------------

type PipeOptions = { preventClose: boolean; preventAbort: boolean; preventCancel: boolean; signal: Dynamic };

function readPipeOptions(options: Dynamic): PipeOptions {
	if (options === undefined || options === null) {
		return { preventClose: false, preventAbort: false, preventCancel: false, signal: undefined };
	}
	if (typeof options !== "object" && typeof options !== "function") throw invalidArgType("options", "Object", options);
	const preventAbort = Boolean(options.preventAbort);
	const preventCancel = Boolean(options.preventCancel);
	const preventClose = Boolean(options.preventClose);
	const signal = options.signal;
	if (signal !== undefined && (signal === null || typeof signal !== "object" || !("aborted" in signal) || typeof signal.addEventListener !== "function")) {
		throw new TypeError("The pipe options' 'signal' property must be an AbortSignal");
	}
	return { preventClose, preventAbort, preventCancel, signal };
}

export function readableStreamPipeTo(
	source: ReadableStreamInternal,
	dest: WritableStreamInternal,
	preventClose: boolean,
	preventAbort: boolean,
	preventCancel: boolean,
	signal: Dynamic,
): Promise<undefined> {
	const reader = acquireDefaultReader(source);
	const writer = acquireWritableStreamDefaultWriter(dest);
	source.disturbed = true;
	let shuttingDown = false;
	let currentWrite: Promise<unknown> = Promise.resolve(undefined);
	const result = deferred<undefined>();
	let abortAlgorithm: (() => void) | undefined;

	const finalize = (isError: boolean, error?: unknown): void => {
		writableStreamDefaultWriterRelease(writer);
		defaultReaderRelease(reader);
		if (signal !== undefined && abortAlgorithm !== undefined) signal.removeEventListener("abort", abortAlgorithm);
		if (isError) result.reject(error);
		else result.resolve(undefined);
	};
	const waitForWritesToFinish = (): Promise<unknown> => {
		const oldCurrentWrite = currentWrite;
		return currentWrite.then(() => (oldCurrentWrite !== currentWrite ? waitForWritesToFinish() : undefined));
	};
	const shutdownWithAction = (action: () => Promise<unknown>, originalIsError: boolean, originalError?: unknown): void => {
		if (shuttingDown) return;
		shuttingDown = true;
		const doTheRest = (): void => {
			uponPromise(
				action(),
				() => finalize(originalIsError, originalError),
				(newError) => finalize(true, newError),
			);
		};
		if (dest.state === "writable" && !writableStreamCloseQueuedOrInFlight(dest)) {
			uponPromise(waitForWritesToFinish(), doTheRest);
		} else {
			doTheRest();
		}
	};
	const shutdown = (isError: boolean, error?: unknown): void => {
		if (shuttingDown) return;
		shuttingDown = true;
		if (dest.state === "writable" && !writableStreamCloseQueuedOrInFlight(dest)) {
			uponPromise(waitForWritesToFinish(), () => finalize(isError, error));
		} else {
			finalize(isError, error);
		}
	};

	if (signal !== undefined) {
		abortAlgorithm = (): void => {
			const error = signal.reason;
			const actions: (() => Promise<unknown>)[] = [];
			if (!preventAbort) {
				actions.push(() => (dest.state === "writable" ? writableStreamAbort(dest, error) : Promise.resolve(undefined)));
			}
			if (!preventCancel) {
				actions.push(() => (source.state === "readable" ? readableStreamCancel(source, error) : Promise.resolve(undefined)));
			}
			shutdownWithAction(() => Promise.all(actions.map((action) => action())), true, error);
		};
		if (signal.aborted) {
			abortAlgorithm();
			return result.promise;
		}
		signal.addEventListener("abort", abortAlgorithm, { once: true });
	}

	const writerInternal = writer as WriterInternal;
	const pipeStep = (): Promise<boolean> => {
		if (shuttingDown) return Promise.resolve(true);
		return writerInternal.ready.promise.then(() => {
			const { promise, resolve, reject } = Promise.withResolvers<boolean>();
			defaultReaderRead(reader, {
				chunk(chunk) {
					currentWrite = writableStreamDefaultWriterWrite(writer, chunk);
					markHandled(currentWrite);
					resolve(false);
				},
				close: () => resolve(true),
				error: reject,
			});
			return promise;
		});
	};
	const pipeLoop = (): void => {
		pipeStep().then(
			(done) => {
				if (done) return;
				pipeLoop();
			},
			() => {},
		);
	};

	// Errors must be propagated forward.
	const onSourceErrored = (storedError: unknown): void => {
		if (!preventAbort) shutdownWithAction(() => writableStreamAbort(dest, storedError), true, storedError);
		else shutdown(true, storedError);
	};
	// Errors must be propagated backward.
	const onDestErrored = (storedError: unknown): void => {
		if (!preventCancel) shutdownWithAction(() => readableStreamCancel(source, storedError), true, storedError);
		else shutdown(true, storedError);
	};
	// Closing must be propagated forward.
	const onSourceClosed = (): void => {
		if (!preventClose) shutdownWithAction(() => writableStreamDefaultWriterCloseWithErrorPropagation(writer), false);
		else shutdown(false);
	};

	if (source.state === "errored") onSourceErrored(source.storedError);
	else uponPromise(reader.closed.promise, onSourceClosed, onSourceErrored);

	if (dest.state === "errored" || dest.state === "erroring") onDestErrored(dest.storedError);
	else uponPromise(writerInternal.closed.promise, undefined, onDestErrored);

	if (!shuttingDown && source.state === "closed") onSourceClosed();

	// Closing must be propagated backward.
	if (!shuttingDown && (writableStreamCloseQueuedOrInFlight(dest) || dest.state === "closed")) {
		const destClosed = new TypeError("the destination writable stream closed before all data could be piped to it");
		if (!preventCancel) shutdownWithAction(() => readableStreamCancel(source, destClosed), true, destClosed);
		else shutdown(true, destClosed);
	}

	markHandled(result.promise);
	if (!shuttingDown) pipeLoop();
	return result.promise;
}

// ---------------------------------------------------------------------------------------
// Async iteration and ReadableStream.from.
// ---------------------------------------------------------------------------------------

function findAsyncIteratorPrototype(): object {
	let proto = Object.getPrototypeOf((async function* () {})());
	while (proto !== null && !Object.hasOwn(proto, Symbol.asyncIterator)) proto = Object.getPrototypeOf(proto);
	return proto ?? Object.prototype;
}

type IteratorState = {
	reader: DefaultReaderInternal | undefined;
	stream: ReadableStreamInternal;
	preventCancel: boolean;
	ongoing: Promise<IteratorResult<unknown>> | undefined;
	finished: boolean;
};

/** The iterator's state, a non-enumerable own property of each iterator object. */
const kIteratorState = Symbol("ReadableStreamAsyncIterator.state");

function iteratorStateOf(value: unknown, method: string): IteratorState {
	const state: IteratorState | undefined = isObject(value) ? (value as Dynamic)[kIteratorState] : undefined;
	if (state === undefined) throw new TypeError(`ReadableStreamAsyncIterator.${method} called on an incompatible receiver`);
	return state;
}

function iteratorNextSteps(state: IteratorState): Promise<IteratorResult<unknown>> {
	if (state.finished) return Promise.resolve({ value: undefined, done: true });
	if (state.reader === undefined) {
		if (state.stream.reader !== undefined) return Promise.reject(invalidState("ReadableStream is locked"));
		state.reader = acquireDefaultReader(state.stream);
	}
	const reader = state.reader;
	const { promise, resolve, reject } = Promise.withResolvers<IteratorResult<unknown>>();
	defaultReaderRead(reader, {
		chunk: (value) => resolve({ value, done: false }),
		close: () => {
			state.finished = true;
			defaultReaderRelease(reader);
			resolve({ value: undefined, done: true });
		},
		error: (error) => {
			state.finished = true;
			defaultReaderRelease(reader);
			reject(error);
		},
	});
	return promise;
}

function iteratorReturnSteps(state: IteratorState, value: unknown): Promise<IteratorResult<unknown>> {
	if (state.finished) return Promise.resolve({ value, done: true });
	state.finished = true;
	const reader = state.reader;
	if (reader === undefined) {
		if (!state.preventCancel && state.stream.reader === undefined) {
			return readableStreamCancel(state.stream, value).then(() => ({ value, done: true }));
		}
		return Promise.resolve({ value, done: true });
	}
	if (reader.stream === undefined) return Promise.resolve({ value, done: true });
	if (!state.preventCancel) {
		const result = readerGenericCancel(reader, value);
		defaultReaderRelease(reader);
		return result.then(() => ({ value, done: true }));
	}
	defaultReaderRelease(reader);
	return Promise.resolve({ value, done: true });
}

const asyncIteratorPrototype = Object.create(findAsyncIteratorPrototype(), {
	next: {
		value: function next(): Promise<IteratorResult<unknown>> {
			let state: IteratorState;
			try {
				state = iteratorStateOf(this, "next");
			} catch (error) {
				return Promise.reject(error);
			}
			const run = (): Promise<IteratorResult<unknown>> => iteratorNextSteps(state);
			const previous = state.ongoing;
			const current = previous === undefined ? run() : previous.then(run, run);
			state.ongoing = current;
			const clear = (): void => {
				if (state.ongoing === current) state.ongoing = undefined;
			};
			current.then(clear, clear);
			return current;
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
	return: {
		value: function (value: unknown): Promise<IteratorResult<unknown>> {
			let state: IteratorState;
			try {
				state = iteratorStateOf(this, "return");
			} catch (error) {
				return Promise.reject(error);
			}
			const run = (): Promise<IteratorResult<unknown>> => iteratorReturnSteps(state, value);
			const previous = state.ongoing;
			return previous === undefined ? run() : previous.then(run, run);
		},
		writable: true,
		enumerable: true,
		configurable: true,
	},
});
setName(asyncIteratorPrototype.return, "return");

function createAsyncIterator(stream: ReadableStreamInternal, preventCancel: boolean): AsyncIterableIterator<unknown> {
	if (stream.reader !== undefined) throw invalidState("ReadableStream is locked");
	const reader = acquireDefaultReader(stream);
	const iterator = Object.create(asyncIteratorPrototype);
	const state: IteratorState = { reader, stream, preventCancel, ongoing: undefined, finished: false };
	Object.defineProperty(iterator, kIteratorState, { value: state, writable: false, enumerable: false, configurable: false });
	return iterator;
}

/** `ReadableStreamFromIterable`: a stream over a sync or async iterable. */
export function readableStreamFromIterable(asyncIterable: unknown): ReadableStreamInternal {
	let method: Dynamic = asyncIterable == null ? undefined : (asyncIterable as Dynamic)[Symbol.asyncIterator];
	let isAsync = true;
	if (method == null) {
		method = asyncIterable == null ? undefined : (asyncIterable as Dynamic)[Symbol.iterator];
		isAsync = false;
	}
	if (typeof method !== "function") {
		const shown = inspect(asyncIterable);
		throw codedError("ERR_ARG_NOT_ITERABLE", `${shown} must be iterable`, TypeError);
	}
	const iterator: Dynamic = method.call(asyncIterable);
	if (iterator === null || typeof iterator !== "object") throw new TypeError("The iterator method must return an object");
	const nextMethod = iterator.next;
	const step = (): Promise<IteratorResult<unknown>> => {
		let result: unknown;
		try {
			result = nextMethod.call(iterator);
		} catch (error) {
			return Promise.reject(error);
		}
		if (isAsync) return Promise.resolve(result as Promise<IteratorResult<unknown>>);
		if (result === null || typeof result !== "object") return Promise.reject(new TypeError("The iterator.next() method must return an object"));
		const record = result as IteratorResult<unknown>;
		if (record.done) return Promise.resolve(record);
		return Promise.resolve(record.value).then((value) => ({ value, done: false }));
	};
	let stream!: ReadableStreamInternal;
	const pullAlgorithm = (): Promise<undefined> =>
		step().then((result) => {
			if (result === null || typeof result !== "object") throw new TypeError("The iterator.next() method must return an object");
			if (result.done) defaultControllerClose(stream.controller as DefaultControllerInternal);
			else defaultControllerEnqueue(stream.controller as DefaultControllerInternal, result.value);
			return undefined;
		});
	const cancelAlgorithm = (reason: unknown): Promise<undefined> => {
		let returnMethod: Dynamic;
		try {
			returnMethod = iterator.return;
		} catch (error) {
			return Promise.reject(error);
		}
		if (returnMethod == null) return Promise.resolve(undefined);
		let result: unknown;
		try {
			result = returnMethod.call(iterator, reason);
		} catch (error) {
			return Promise.reject(error);
		}
		return Promise.resolve(result).then((value) => {
			if (value === null || typeof value !== "object") throw new TypeError("The iterator.return() method must return an object");
			return undefined;
		});
	};
	stream = createReadableStream(() => undefined, pullAlgorithm, cancelAlgorithm, 0);
	return stream;
}

// ---------------------------------------------------------------------------------------
// Whole-stream consumers (Bun's ReadableStream.prototype.text/json/bytes/blob, bodies).
// ---------------------------------------------------------------------------------------

/** The Blob constructor, registered by `internal:blob` (which imports this module). */
let blobFactory: ((bytes: Uint8Array, type: string) => unknown) | undefined;

export function registerBlobFactory(factory: (bytes: Uint8Array, type: string) => unknown): void {
	blobFactory = factory;
}

function chunkError(): TypeError {
	return new TypeError("Expected text, ArrayBuffer or ArrayBufferView");
}

/**
 * Collects a stream's chunks as byte arrays (strings as UTF-8), or rejects with its error. A
 * body consumer (`keepLocked`) leaves the stream locked to its reader, as Fetch's "fully read"
 * does; Bun's stream methods release it.
 */
export function readAllChunks(stream: ReadableStreamInternal, keepLocked = false): Promise<{ chunks: Uint8Array[]; size: number; text: string | null }> {
	if (stream.disturbed) return Promise.reject(invalidState("ReadableStream has already been used"));
	if (stream.reader !== undefined) return Promise.reject(invalidState("ReadableStream is locked"));
	const reader = acquireDefaultReader(stream);
	const direct = stream.direct;
	if (direct !== undefined) direct.oneShot = true;
	const chunks: Uint8Array[] = [];
	let size = 0;
	let strings: string[] | null = [];
	const take = (chunk: unknown): void => {
		if (typeof chunk === "string") {
			if (strings !== null) {
				strings.push(chunk);
				return;
			}
			const bytes = utf8(chunk);
			chunks.push(bytes);
			size += bytes.length;
			return;
		}
		if (!ArrayBuffer.isView(chunk) && !isAnyArrayBuffer(chunk)) throw chunkError();
		if (strings !== null) {
			for (const text of strings) {
				const bytes = utf8(text);
				chunks.push(bytes);
				size += bytes.length;
			}
			strings = null;
		}
		const bytes = viewBytes(chunk);
		if (bytes.length === 0) return;
		chunks.push(bytes);
		size += bytes.length;
	};
	const { promise, resolve, reject } = Promise.withResolvers<{ chunks: Uint8Array[]; size: number; text: string | null }>();
	const finish = (): void => {
		if (!keepLocked) defaultReaderRelease(reader);
		resolve({ chunks, size, text: strings === null ? null : strings.join("") });
	};
	const fail = (error: unknown): void => {
		if (!keepLocked && reader.stream !== undefined) defaultReaderRelease(reader);
		reject(error);
	};
	const loop = (): void => {
		// Drain what is queued synchronously, then wait for the next chunk.
		for (;;) {
			const current = reader.stream as ReadableStreamInternal;
			const controller = current.controller;
			if (current.state === "readable" && !controller.byte && controller.queue.length > 0) {
				let chunk: unknown;
				let failure: unknown;
				let failed = false;
				defaultReaderRead(reader, {
					chunk: (value) => {
						chunk = value;
					},
					close: () => {},
					error: (error) => {
						failed = true;
						failure = error;
					},
				});
				if (failed) return fail(failure);
				try {
					take(chunk);
				} catch (error) {
					readableStreamCancel(current, error);
					return fail(error);
				}
				continue;
			}
			if (current.state === "closed") return finish();
			if (current.state === "errored") return fail(current.storedError);
			break;
		}
		defaultReaderRead(reader, {
			chunk: (value) => {
				try {
					take(value);
				} catch (error) {
					const current = reader.stream as ReadableStreamInternal;
					readableStreamCancel(current, error);
					fail(error);
					return;
				}
				queueMicrotask(loop);
			},
			close: finish,
			error: fail,
		});
	};
	loop();
	return promise;
}

/** A stream's whole content as bytes. */
export function readAllBytes(stream: ReadableStreamInternal): Promise<Uint8Array> {
	return readAllChunks(stream).then(({ chunks, size, text }) => (text !== null ? utf8(text) : concatBytes(chunks, size)));
}

/** A stream's whole content as UTF-8 text. */
export function readAllText(stream: ReadableStreamInternal): Promise<string> {
	return readAllChunks(stream).then(({ chunks, size, text }) => (text !== null ? text : decodeUtf8(concatBytes(chunks, size, true))));
}

function consumeStream(stream: ReadableStreamInternal, kind: "text" | "json" | "bytes" | "blob"): Promise<unknown> {
	switch (kind) {
		case "text":
			return readAllText(stream);
		case "json":
			return readAllText(stream).then((text) => JSON.parse(text));
		case "bytes":
			return readAllBytes(stream);
		default:
			return readAllBytes(stream).then((bytes) => (blobFactory as (bytes: Uint8Array, type: string) => unknown)(bytes, ""));
	}
}

/** Whether a stream has been read from or canceled. */
export function isReadableStreamDisturbed(stream: ReadableStreamInternal): boolean {
	return stream.disturbed;
}

// ---------------------------------------------------------------------------------------
// Class attributes.
// ---------------------------------------------------------------------------------------

/** `Symbol.for` keys `node:stream` uses to recognize web streams' state. */
const kIsReadable = Symbol.for("nodejs.stream.readable");
const kIsErrored = Symbol.for("nodejs.stream.errored");
const kIsDisturbed = Symbol.for("nodejs.stream.disturbed");

webidl(ReadableStream, "ReadableStream", ["locked", "cancel", "getReader", "pipeThrough", "pipeTo", "tee", "values", "blob", "bytes", "json", "text"]);
Object.defineProperty(ReadableStream, "from", { enumerable: true });
Object.defineProperty(ReadableStream.prototype, Symbol.asyncIterator, {
	value: ReadableStream.prototype.values,
	writable: true,
	enumerable: false,
	configurable: true,
});
{
	const stateGetters = [
		function () {
			const stream = streamOf(this);
			return stream !== undefined && stream.state === "readable";
		},
		function () {
			const stream = streamOf(this);
			return stream !== undefined && stream.state === "errored";
		},
		function () {
			const stream = streamOf(this);
			return stream !== undefined && stream.disturbed;
		},
	];
	const keys = [kIsReadable, kIsErrored, kIsDisturbed];
	for (let i = 0; i < keys.length; i++) {
		setName(stateGetters[i], "get ");
		Object.defineProperty(ReadableStream.prototype, keys[i], { get: stateGetters[i], enumerable: false, configurable: true });
	}
}
webidl(ReadableStreamDefaultReader, "ReadableStreamDefaultReader", ["closed", "cancel", "read", "readMany", "releaseLock"]);
webidl(ReadableStreamBYOBReader, "ReadableStreamBYOBReader", ["closed", "cancel", "read", "releaseLock"]);
webidl(ReadableStreamDefaultController, "ReadableStreamDefaultController", ["desiredSize", "close", "enqueue", "error"]);
webidl(ReadableByteStreamController, "ReadableByteStreamController", ["byobRequest", "desiredSize", "close", "enqueue", "error"]);
webidl(ReadableStreamBYOBRequest, "ReadableStreamBYOBRequest", ["view", "respond", "respondWithNewView"]);

defineInspect(ReadableStream, (self) => {
	const stream = streamOf(self);
	return stream === undefined ? {} : { locked: stream.reader !== undefined, state: stream.state, supportsBYOB: stream.controller.byte };
});
defineInspect(ReadableStreamDefaultReader, (self) => {
	const reader = defaultReaderOf(self);
	return reader === undefined ? {} : { stream: reader.stream?.object, readRequests: reader.readRequests.length, close: reader.closed.promise };
});
defineInspect(ReadableStreamBYOBReader, (self) => {
	const reader = byobReaderOf(self);
	return reader === undefined ? {} : { stream: reader.stream?.object, requestIntoRequests: reader.readIntoRequests.length, close: reader.closed.promise };
});
defineInspect(ReadableStreamDefaultController, (self) => {
	const controller = defaultControllerOf(self);
	return controller === undefined ? {} : { stream: controller.stream.object };
});
defineInspect(ReadableByteStreamController, (self) => {
	const controller = byteControllerOf(self);
	return controller === undefined ? {} : { stream: controller.stream.object };
});
defineInspect(ReadableStreamBYOBRequest, (self) => {
	const request = byobRequestOf(self);
	return request === undefined ? {} : { view: request.view, controller: request.controller?.object };
});

