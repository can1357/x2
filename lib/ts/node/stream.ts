// node:stream — Node's stream classes (lib/internal/streams/*.js at v26): `Readable`,
// `Writable`, `Duplex`, `Transform`, `PassThrough`, the legacy `Stream` base, `pipeline`,
// `finished` and the stream predicates.
//
// The state machines follow Node's line by line, so events, callbacks and backpressure come
// in Node's order:
// - Readable: flowing (`'data'`, `resume`/`pause`, `pipe`) and paused (`'readable'` +
//   `read(n)`) modes over a buffer bounded by `highWaterMark` (64 KiB, 16 objects); `push`
//   returns false once the buffer is full, and `_read` is called again only when it drains.
//   `'end'` is emitted on a later tick, after the buffer emptied; `setEncoding` decodes with
//   `node:string_decoder` across chunk boundaries. Async iteration reads through `'readable'`.
// - Writable: one `_write` (or `_writev` over the buffered chunks) at a time; `write` returns
//   false past `highWaterMark` and `'drain'` follows once the buffer emptied; callbacks of
//   synchronous writes run on the next tick; `end` runs `_final`, then `'finish'`.
// - Destruction (`destroy`, `_destroy`, `_construct`, `autoDestroy`, `emitClose`) emits
//   `'error'` then `'close'` on later ticks, at most once each.
// - Web stream adapters (lib/internal/webstreams/adapters.js): `Readable.toWeb`,
//   `Writable.toWeb`, `Duplex.toWeb`.
// Not here: `compose`, `duplexPair`, the iterator helpers (`map`, `filter`, …),
// `Duplex.from` of non-stream values and the `fromWeb` adapters (`node:stream/web` is the
// WHATWG streams of the web globals).

import { nextTick } from "internal:loop";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { StringDecoder } from "node:string_decoder";
import { AbortError, codedError, invalidArgType, invalidArgValue, invalidReturnValue, methodNotImplemented, missingArgs, unknownEncoding } from "internal:errors";
import { validateObject, validateOneOf } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (err?: Dynamic) => void;

const nop = (): void => {};

let defaultHighWaterMark = 65536;
let defaultObjectHighWaterMark = 16;

/** Node's default `highWaterMark` for byte (`objectMode` false) or object streams. */
export function getDefaultHighWaterMark(objectMode: boolean): number {
	return objectMode ? defaultObjectHighWaterMark : defaultHighWaterMark;
}

export function setDefaultHighWaterMark(objectMode: boolean, value: number): void {
	if (typeof value !== "number" || !Number.isInteger(value) || value < 0) throw invalidArgValue("value", value);
	if (objectMode) defaultObjectHighWaterMark = value;
	else defaultHighWaterMark = value;
}

function highWaterMarkFrom(options: Dynamic, isDuplex: boolean, duplexKey: string): number | undefined {
	if (options == null) return undefined;
	if (options.highWaterMark != null) return options.highWaterMark;
	return isDuplex ? options[duplexKey] : undefined;
}

function getHighWaterMark(options: Dynamic, duplexKey: string, isDuplex: boolean, objectMode: boolean): number {
	const hwm = highWaterMarkFrom(options, isDuplex, duplexKey);
	if (hwm != null) {
		if (!Number.isInteger(hwm) || hwm < 0) {
			const name = isDuplex ? `options.${duplexKey}` : "options.highWaterMark";
			throw invalidArgValue(name, hwm);
		}
		return Math.floor(hwm);
	}
	return getDefaultHighWaterMark(objectMode);
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

const errPushAfterEof = () => codedError("ERR_STREAM_PUSH_AFTER_EOF", "stream.push() after EOF");
const errUnshiftAfterEnd = () => codedError("ERR_STREAM_UNSHIFT_AFTER_END_EVENT", "stream.unshift() after end event");
const errWriteAfterEnd = () => codedError("ERR_STREAM_WRITE_AFTER_END", "write after end");
const errDestroyed = (name: string) => codedError("ERR_STREAM_DESTROYED", `Cannot call ${name} after a stream was destroyed`);
const errNullValues = () => codedError("ERR_STREAM_NULL_VALUES", "May not write null values to stream", TypeError);
const errMultipleCallback = () => codedError("ERR_MULTIPLE_CALLBACK", "Callback called multiple times");
const errAlreadyFinished = (name: string) => codedError("ERR_STREAM_ALREADY_FINISHED", `Cannot call ${name} after a stream was finished`);
export const errPrematureClose = () => codedError("ERR_STREAM_PREMATURE_CLOSE", "Premature close");
const errChunkType = (chunk: unknown) => invalidArgType("chunk", ["string", "Buffer", "TypedArray", "DataView"], chunk);

function aggregateTwoErrors(inner: Dynamic, outer: Dynamic): Dynamic {
	if (inner && outer && inner !== outer) {
		if (Array.isArray(outer.errors)) {
			outer.errors.push(inner);
			return outer;
		}
		const err: Dynamic = new AggregateError([outer, inner], outer.message);
		err.code = outer.code;
		return err;
	}
	return inner || outer;
}

// ---------------------------------------------------------------------------------------
// Predicates (lib/internal/streams/utils.js).
// ---------------------------------------------------------------------------------------

export function isReadableNodeStream(obj: Dynamic, strict = false): boolean {
	return !!(
		obj &&
		typeof obj.pipe === "function" &&
		typeof obj.on === "function" &&
		(!strict || (typeof obj.pause === "function" && typeof obj.resume === "function")) &&
		(!obj._writableState || obj._readableState?.readable !== false) &&
		(!obj._writableState || obj._readableState)
	);
}

export function isWritableNodeStream(obj: Dynamic): boolean {
	return !!(obj && typeof obj.write === "function" && typeof obj.on === "function" && (!obj._readableState || obj._writableState?.writable !== false));
}

export function isNodeStream(obj: Dynamic): boolean {
	return !!(
		obj &&
		(obj._readableState || obj._writableState || (typeof obj.write === "function" && typeof obj.on === "function") || (typeof obj.pipe === "function" && typeof obj.on === "function"))
	);
}

function isIterable(obj: Dynamic, isAsync?: boolean): boolean {
	if (obj == null) return false;
	if (isAsync === true) return typeof obj[Symbol.asyncIterator] === "function";
	if (isAsync === false) return typeof obj[Symbol.iterator] === "function";
	return typeof obj[Symbol.asyncIterator] === "function" || typeof obj[Symbol.iterator] === "function";
}

export function isDestroyed(stream: Dynamic): boolean | null {
	if (!isNodeStream(stream)) return null;
	const state = stream._writableState || stream._readableState;
	return !!(stream.destroyed || stream[kIsDestroyed] || state?.destroyed);
}

function isWritableEnded(stream: Dynamic): boolean | null {
	if (!isWritableNodeStream(stream)) return null;
	if (stream.writableEnded === true) return true;
	const wState = stream._writableState;
	if (wState?.errored) return false;
	if (typeof wState?.ended !== "boolean") return null;
	return wState.ended;
}

function isWritableFinished(stream: Dynamic, strict?: boolean): boolean | null {
	if (!isWritableNodeStream(stream)) return null;
	if (stream.writableFinished === true) return true;
	const wState = stream._writableState;
	if (wState?.errored) return false;
	if (typeof wState?.finished !== "boolean") return null;
	return !!(wState.finished || (strict === false && wState.ended === true && wState.length === 0));
}

function isReadableFinished(stream: Dynamic, strict?: boolean): boolean | null {
	if (!isReadableNodeStream(stream)) return null;
	const rState = stream._readableState;
	if (rState?.errored) return false;
	if (typeof rState?.endEmitted !== "boolean") return null;
	return !!(rState.endEmitted || (strict === false && rState.ended === true && rState.length === 0));
}

export function isReadable(stream: Dynamic): boolean | null {
	if (stream && stream[kIsReadable] != null) return stream[kIsReadable];
	if (typeof stream?.readable !== "boolean") return null;
	if (isDestroyed(stream)) return false;
	return isReadableNodeStream(stream) && stream.readable && !isReadableFinished(stream);
}

export function isWritable(stream: Dynamic): boolean | null {
	if (typeof stream?.writable !== "boolean") return null;
	if (isDestroyed(stream)) return false;
	return isWritableNodeStream(stream) && stream.writable && !isWritableEnded(stream);
}

function isFinished(stream: Dynamic, opts?: Dynamic): boolean | null {
	if (!isNodeStream(stream)) return null;
	if (isDestroyed(stream)) return true;
	if (opts?.readable !== false && isReadable(stream)) return false;
	if (opts?.writable !== false && isWritable(stream)) return false;
	return true;
}

function isWritableErrored(stream: Dynamic): Dynamic {
	if (!isNodeStream(stream)) return null;
	if (stream.writableErrored) return stream.writableErrored;
	return stream._writableState?.errored ?? null;
}

function isReadableErrored(stream: Dynamic): Dynamic {
	if (!isNodeStream(stream)) return null;
	if (stream.readableErrored) return stream.readableErrored;
	return stream._readableState?.errored ?? null;
}

function isClosed(stream: Dynamic): boolean | null {
	if (!isNodeStream(stream)) return null;
	const wState = stream._writableState;
	const rState = stream._readableState;
	if (typeof wState?.closed === "boolean" || typeof rState?.closed === "boolean") return wState?.closed || rState?.closed;
	if (typeof stream.closed === "boolean" && isOutgoingMessage(stream)) return stream.closed;
	return null;
}

function isOutgoingMessage(stream: Dynamic): boolean {
	return typeof stream._closed === "boolean" && typeof stream._defaultKeepAlive === "boolean" && typeof stream._removedConnection === "boolean" && typeof stream._removedContLen === "boolean";
}

function isServerResponse(stream: Dynamic): boolean {
	return typeof stream._sent100 === "boolean" && isOutgoingMessage(stream);
}

function isServerRequest(stream: Dynamic): boolean {
	return typeof stream._consuming === "boolean" && typeof stream._dumped === "boolean" && stream.req?.upgradeOrConnect === undefined;
}

function isRequest(stream: Dynamic): boolean {
	return !!(stream && typeof stream.setHeader === "function" && typeof stream.abort === "function");
}

function willEmitClose(stream: Dynamic): boolean | null {
	if (!isNodeStream(stream)) return null;
	const state = stream._writableState || stream._readableState;
	return (!state && isServerResponse(stream)) || !!(state && state.autoDestroy && state.emitClose && state.closed === false);
}

export function isErrored(stream: Dynamic): boolean {
	return !!(stream && (stream[kIsErrored] ?? stream.readableErrored ?? stream.writableErrored ?? stream._readableState?.errorEmitted ?? stream._writableState?.errorEmitted ?? stream._readableState?.errored ?? stream._writableState?.errored));
}

export function isDisturbed(stream: Dynamic): boolean {
	return !!(stream && (stream[kIsDisturbed] ?? (stream.readableDidRead || stream.readableAborted)));
}

const kIsDestroyed = Symbol.for("nodejs.stream.destroyed");
/** Registry keys `internal:webstreams/readable` publishes for a web stream's state. */
const kIsReadable = Symbol.for("nodejs.stream.readable");
const kIsErrored = Symbol.for("nodejs.stream.errored");
const kIsDisturbed = Symbol.for("nodejs.stream.disturbed");
const kOnFinished = Symbol("kOnFinished");
const kPaused = Symbol("kPaused");
const kDestroy = Symbol("kDestroy");
const kConstruct = Symbol("kConstruct");
const kCallback = Symbol("kCallback");

// ---------------------------------------------------------------------------------------
// Destruction (lib/internal/streams/destroy.js).
// ---------------------------------------------------------------------------------------

function checkError(err: Dynamic, w: Dynamic, r: Dynamic): void {
	if (err) {
		if (w && !w.errored) w.errored = err;
		if (r && !r.errored) r.errored = err;
	}
}

function destroyImpl(self: Dynamic, err?: Dynamic, cb?: Callback): Dynamic {
	const r = self._readableState;
	const w = self._writableState;
	const s = w || r;
	if ((w && w.destroyed) || (r && r.destroyed)) {
		if (typeof cb === "function") cb();
		return self;
	}
	if (err) {
		if (w && !w.errored) w.errored = err;
		if (r && !r.errored) r.errored = err;
	}
	if (w) w.destroyed = true;
	if (r) r.destroyed = true;
	if (!s.constructed) {
		self.once(kDestroy, function (this: Dynamic, er: Dynamic) {
			destroyNow(this, aggregateTwoErrors(er, err), cb);
		});
	} else {
		destroyNow(self, err, cb);
	}
	return self;
}

function destroyNow(self: Dynamic, err: Dynamic, cb?: Callback): void {
	let called = false;
	function onDestroy(err: Dynamic): void {
		if (called) return;
		called = true;
		const r = self._readableState;
		const w = self._writableState;
		checkError(err, w, r);
		if (w) w.closed = true;
		if (r) r.closed = true;
		if (typeof cb === "function") cb(err);
		if (err) nextTick(emitErrorCloseNT, self, err);
		else nextTick(emitCloseNT, self);
	}
	try {
		self._destroy(err || null, onDestroy);
	} catch (e) {
		onDestroy(e);
	}
}

function emitErrorCloseNT(self: Dynamic, err: Dynamic): void {
	emitErrorNT(self, err);
	emitCloseNT(self);
}

function emitCloseNT(self: Dynamic): void {
	const r = self._readableState;
	const w = self._writableState;
	if (w) w.closeEmitted = true;
	if (r) r.closeEmitted = true;
	if ((w && w.emitClose) || (r && r.emitClose)) self.emit("close");
}

function emitErrorNT(self: Dynamic, err: Dynamic): void {
	const r = self._readableState;
	const w = self._writableState;
	if ((w && w.errorEmitted) || (r && r.errorEmitted)) return;
	if (w) w.errorEmitted = true;
	if (r) r.errorEmitted = true;
	self.emit("error", err);
}

function undestroy(this: Dynamic): void {
	const r = this._readableState;
	const w = this._writableState;
	if (r) {
		r.constructed = true;
		r.closed = false;
		r.closeEmitted = false;
		r.destroyed = false;
		r.errored = null;
		r.errorEmitted = false;
		r.reading = false;
		r.ended = r.readable === false;
		r.endEmitted = r.readable === false;
	}
	if (w) {
		w.constructed = true;
		w.destroyed = false;
		w.closed = false;
		w.closeEmitted = false;
		w.errored = null;
		w.errorEmitted = false;
		w.finalCalled = false;
		w.prefinished = false;
		w.ended = w.writable === false;
		w.ending = w.writable === false;
		w.finished = w.writable === false;
	}
}

/** Emits `err` as Node's `errorOrDestroy`: through `destroy` when the stream auto-destroys. */
export function errorOrDestroy(stream: Dynamic, err: Dynamic, sync?: boolean): void {
	const r = stream._readableState;
	const w = stream._writableState;
	if ((w && w.destroyed) || (r && r.destroyed)) return;
	if ((r && r.autoDestroy) || (w && w.autoDestroy)) {
		stream.destroy(err);
	} else if (err) {
		if (w && !w.errored) w.errored = err;
		if (r && !r.errored) r.errored = err;
		if (sync) nextTick(emitErrorNT, stream, err);
		else emitErrorNT(stream, err);
	}
}

function constructStream(stream: Dynamic, cb: Callback): void {
	if (typeof stream._construct !== "function") return;
	const r = stream._readableState;
	const w = stream._writableState;
	if (r) r.constructed = false;
	if (w) w.constructed = false;
	stream.once(kConstruct, cb);
	if (stream.listenerCount(kConstruct) > 1) return;
	nextTick(constructNT, stream);
}

function constructNT(stream: Dynamic): void {
	let called = false;
	function onConstruct(err?: Dynamic): void {
		if (called) {
			errorOrDestroy(stream, err ?? errMultipleCallback());
			return;
		}
		called = true;
		const r = stream._readableState;
		const w = stream._writableState;
		const s = w || r;
		if (r) r.constructed = true;
		if (w) w.constructed = true;
		if (s.destroyed) stream.emit(kDestroy, err);
		else if (err) errorOrDestroy(stream, err, true);
		else stream.emit(kConstruct);
	}
	try {
		stream._construct((err?: Dynamic) => nextTick(onConstruct, err));
	} catch (err) {
		nextTick(onConstruct, err);
	}
}

/** Destroys any stream-like value (`destroyImpl.destroyer`). */
export function destroyer(stream: Dynamic, err?: Dynamic): void {
	if (!stream || isDestroyed(stream)) return;
	if (!err && !isFinished(stream)) err = new AbortError();
	if (isServerRequest(stream)) {
		stream.socket = null;
		stream.destroy(err);
	} else if (isRequest(stream)) {
		stream.abort();
	} else if (isRequest(stream.req)) {
		stream.req.abort();
	} else if (typeof stream.destroy === "function") {
		stream.destroy(err);
	} else if (typeof stream.close === "function") {
		stream.close();
	} else if (err) {
		nextTick((s: Dynamic, e: Dynamic) => s.emit("error", e), stream, err);
	} else {
		nextTick((s: Dynamic) => s.emit("close"), stream);
	}
	if (!stream.destroyed) stream[kIsDestroyed] = true;
}

// ---------------------------------------------------------------------------------------
// Stream (lib/internal/streams/legacy.js).
// ---------------------------------------------------------------------------------------

export class Stream extends EventEmitter {
	constructor(opts?: Dynamic) {
		super(opts);
	}

	/** The legacy `pipe` of a stream that is neither Readable nor Writable. */
	pipe(dest: Dynamic, options?: Dynamic): Dynamic {
		const source: Dynamic = this;
		function ondata(chunk: Dynamic): void {
			if (dest.writable && dest.write(chunk) === false && source.pause) source.pause();
		}
		source.on("data", ondata);
		function ondrain(): void {
			if (source.readable && source.resume) source.resume();
		}
		dest.on("drain", ondrain);
		if (!dest._isStdio && (!options || options.end !== false)) {
			source.on("end", onend);
			source.on("close", onclose);
		}
		let didOnEnd = false;
		function onend(): void {
			if (didOnEnd) return;
			didOnEnd = true;
			dest.end();
		}
		function onclose(): void {
			if (didOnEnd) return;
			didOnEnd = true;
			if (typeof dest.destroy === "function") dest.destroy();
		}
		function onerror(this: Dynamic, er: Dynamic): void {
			cleanup();
			if (this.listenerCount("error") === 0) this.emit("error", er);
		}
		prependListener(source, "error", onerror);
		prependListener(dest, "error", onerror);
		function cleanup(): void {
			source.removeListener("data", ondata);
			dest.removeListener("drain", ondrain);
			source.removeListener("end", onend);
			source.removeListener("close", onclose);
			source.removeListener("error", onerror);
			dest.removeListener("error", onerror);
			source.removeListener("end", cleanup);
			source.removeListener("close", cleanup);
			dest.removeListener("close", cleanup);
		}
		source.on("end", cleanup);
		source.on("close", cleanup);
		dest.on("close", cleanup);
		dest.emit("pipe", source);
		return dest;
	}
}

function prependListener(emitter: Dynamic, event: string, fn: Dynamic): void {
	if (typeof emitter.prependListener === "function") return emitter.prependListener(event, fn);
	if (!emitter._events || !emitter._events[event]) emitter.on(event, fn);
	else if (Array.isArray(emitter._events[event])) emitter._events[event].unshift(fn);
	else emitter._events[event] = [fn, emitter._events[event]];
}

// ---------------------------------------------------------------------------------------
// Readable (lib/internal/streams/readable.js).
// ---------------------------------------------------------------------------------------

/** The buffered chunks of a Readable: an array consumed from `head`. */
class BufferList {
	items: Dynamic[] = [];
	head = 0;

	get length(): number {
		return this.items.length - this.head;
	}

	push(chunk: Dynamic): void {
		this.items.push(chunk);
	}

	unshift(chunk: Dynamic): void {
		if (this.head > 0) this.items[--this.head] = chunk;
		else this.items.unshift(chunk);
	}

	shift(): Dynamic {
		const chunk = this.items[this.head];
		this.items[this.head++] = undefined;
		if (this.head === this.items.length) this.clear();
		else if (this.head > 1024 && this.head * 2 > this.items.length) {
			this.items = this.items.slice(this.head);
			this.head = 0;
		}
		return chunk;
	}

	first(): Dynamic {
		return this.items[this.head];
	}

	clear(): void {
		if (this.items.length !== 0) this.items.length = 0;
		this.head = 0;
	}

	join(separator: string): string {
		let text = "";
		for (let i = this.head; i < this.items.length; i++) text += i === this.head ? this.items[i] : separator + this.items[i];
		return text;
	}

	concat(total: number): Buffer {
		if (this.length === 0) return Buffer.alloc(0);
		const out = Buffer.allocUnsafe(total >>> 0);
		let offset = 0;
		for (let i = this.head; i < this.items.length; i++) {
			out.set(this.items[i], offset);
			offset += this.items[i].length;
		}
		return out;
	}

	/** The first `n` bytes or characters, splitting a chunk when needed. */
	consume(n: number, hasStrings: boolean): Dynamic {
		const first = this.items[this.head];
		if (n < first.length) {
			this.items[this.head] = first.slice(n);
			return first.slice(0, n);
		}
		if (n === first.length) return this.shift();
		if (hasStrings) {
			let text = "";
			while (n > 0) {
				const chunk = this.items[this.head];
				if (n >= chunk.length) {
					text += chunk;
					n -= chunk.length;
					this.shift();
				} else {
					text += chunk.slice(0, n);
					this.items[this.head] = chunk.slice(n);
					n = 0;
				}
			}
			return text;
		}
		const out = Buffer.allocUnsafe(n);
		let offset = 0;
		while (n > 0) {
			const chunk = this.items[this.head];
			if (n >= chunk.length) {
				out.set(chunk, offset);
				offset += chunk.length;
				n -= chunk.length;
				this.shift();
			} else {
				out.set(chunk.subarray(0, n), offset);
				this.items[this.head] = chunk.subarray(n);
				n = 0;
			}
		}
		return out;
	}

	*[Symbol.iterator](): Generator<Dynamic> {
		for (let i = this.head; i < this.items.length; i++) yield this.items[i];
	}
}

export class ReadableState {
	objectMode: boolean;
	highWaterMark: number;
	buffer = new BufferList();
	length = 0;
	pipes: Dynamic[] = [];
	flowing: boolean | null = null;
	ended = false;
	endEmitted = false;
	endScheduled = false;
	reading = false;
	constructed = true;
	sync = true;
	needReadable = false;
	emittedReadable = false;
	readableListening = false;
	resumeScheduled = false;
	errorEmitted = false;
	emitClose: boolean;
	autoDestroy: boolean;
	destroyed = false;
	errored: Dynamic = null;
	closed = false;
	closeEmitted = false;
	defaultEncoding: string;
	awaitDrainWriters: Dynamic = null;
	multiAwaitDrain = false;
	readingMore = false;
	dataEmitted = false;
	decoder: StringDecoder | null = null;
	encoding: string | null = null;
	readable?: boolean;
	[kPaused]: boolean | null = null;

	constructor(options: Dynamic, stream: Dynamic, isDuplex?: boolean) {
		if (options === undefined) {
			this.objectMode = false;
			this.highWaterMark = defaultHighWaterMark;
			this.emitClose = true;
			this.autoDestroy = true;
			this.defaultEncoding = "utf8";
			return;
		}
		if (typeof isDuplex !== "boolean") isDuplex = stream instanceof Duplex;
		this.objectMode = !!options?.objectMode;
		if (isDuplex) this.objectMode = this.objectMode || !!options?.readableObjectMode;
		this.highWaterMark = getHighWaterMark(options, "readableHighWaterMark", isDuplex, this.objectMode);
		this.emitClose = !options || options.emitClose !== false;
		this.autoDestroy = !options || options.autoDestroy !== false;
		const encoding = options?.defaultEncoding;
		if (encoding == null) this.defaultEncoding = "utf8";
		else if (Buffer.isEncoding(encoding)) this.defaultEncoding = String(encoding).toLowerCase() === "utf-8" ? "utf8" : String(encoding).toLowerCase();
		else throw unknownEncoding(encoding);
		if (options?.encoding) {
			this.decoder = new StringDecoder(options.encoding);
			this.encoding = this.decoder.encoding;
		}
	}

	get paused(): boolean | null {
		return this[kPaused];
	}
}

function readableAddChunk(stream: Dynamic, chunk: Dynamic, encoding: Dynamic, addToFront: boolean): boolean {
	const state: ReadableState = stream._readableState;
	let err: Dynamic;
	if (!state.objectMode) {
		if (typeof chunk === "string") {
			encoding = encoding || state.defaultEncoding;
			if (state.encoding !== encoding) {
				if (addToFront && state.encoding) {
					chunk = Buffer.from(chunk, encoding).toString(state.encoding);
				} else {
					chunk = Buffer.from(chunk, encoding);
					encoding = "";
				}
			}
		} else if (chunk instanceof Buffer) {
			encoding = "";
		} else if (chunk instanceof Uint8Array) {
			chunk = new Buffer(chunk.buffer, chunk.byteOffset, chunk.byteLength);
			encoding = "";
		} else if (chunk != null) {
			err = errChunkType(chunk);
		}
	}
	if (err) {
		errorOrDestroy(stream, err);
	} else if (chunk === null) {
		state.reading = false;
		onEofChunk(stream, state);
	} else if (state.objectMode || (chunk && chunk.length > 0)) {
		if (addToFront) {
			if (state.endEmitted) errorOrDestroy(stream, errUnshiftAfterEnd());
			else if (state.destroyed || state.errored) return false;
			else addChunk(stream, state, chunk, true);
		} else if (state.ended) {
			errorOrDestroy(stream, errPushAfterEof());
		} else if (state.destroyed || state.errored) {
			return false;
		} else {
			state.reading = false;
			if (state.decoder && !encoding) {
				chunk = state.decoder.write(chunk);
				if (state.objectMode || chunk.length !== 0) addChunk(stream, state, chunk, false);
				else maybeReadMore(stream, state);
			} else {
				addChunk(stream, state, chunk, false);
			}
		}
	} else if (!addToFront) {
		state.reading = false;
		maybeReadMore(stream, state);
	}
	return !state.ended && (state.length < state.highWaterMark || state.length === 0);
}

function addChunk(stream: Dynamic, state: ReadableState, chunk: Dynamic, addToFront: boolean): void {
	if (state.flowing && state.length === 0 && !state.sync && stream.listenerCount("data") > 0) {
		if (state.multiAwaitDrain) state.awaitDrainWriters.clear();
		else state.awaitDrainWriters = null;
		state.dataEmitted = true;
		stream.emit("data", chunk);
	} else {
		state.length += state.objectMode ? 1 : chunk.length;
		if (addToFront) state.buffer.unshift(chunk);
		else state.buffer.push(chunk);
		if (state.needReadable) emitReadable(stream);
	}
	maybeReadMore(stream, state);
}

const MAX_HWM = 0x40000000;
function computeNewHighWaterMark(n: number): number {
	if (n > MAX_HWM) throw codedError("ERR_OUT_OF_RANGE", `The value of "size" is out of range. It must be <= 1GiB. Received ${n}`, RangeError);
	n--;
	n |= n >>> 1;
	n |= n >>> 2;
	n |= n >>> 4;
	n |= n >>> 8;
	n |= n >>> 16;
	n++;
	return n;
}

function howMuchToRead(n: number, state: ReadableState): number {
	if (n <= 0 || (state.length === 0 && state.ended)) return 0;
	if (state.objectMode) return 1;
	if (Number.isNaN(n)) {
		if (state.flowing && state.length) return state.buffer.first().length;
		return state.length;
	}
	if (n <= state.length) return n;
	return state.ended ? state.length : 0;
}

function onEofChunk(stream: Dynamic, state: ReadableState): void {
	if (state.ended) return;
	if (state.decoder) {
		const chunk = state.decoder.end();
		if (chunk && chunk.length) {
			state.buffer.push(chunk);
			state.length += state.objectMode ? 1 : chunk.length;
		}
	}
	state.ended = true;
	if (state.sync) {
		emitReadable(stream);
	} else {
		state.needReadable = false;
		state.emittedReadable = true;
		emitReadableNT(stream);
	}
}

function emitReadable(stream: Dynamic): void {
	const state: ReadableState = stream._readableState;
	state.needReadable = false;
	if (!state.emittedReadable) {
		state.emittedReadable = true;
		nextTick(emitReadableNT, stream);
	}
}

function emitReadableNT(stream: Dynamic): void {
	const state: ReadableState = stream._readableState;
	if (!state.destroyed && !state.errored && (state.length || state.ended)) {
		stream.emit("readable");
		state.emittedReadable = false;
	}
	state.needReadable = !state.flowing && !state.ended && state.length <= state.highWaterMark;
	flow(stream);
}

function maybeReadMore(stream: Dynamic, state: ReadableState): void {
	if (!state.readingMore && !state.reading && state.constructed) {
		state.readingMore = true;
		nextTick(maybeReadMoreNT, stream, state);
	}
}

function maybeReadMoreNT(stream: Dynamic, state: ReadableState): void {
	while (!state.reading && !state.ended && (state.length < state.highWaterMark || (state.flowing && state.length === 0))) {
		const len = state.length;
		stream.read(0);
		if (len === state.length) break;
	}
	state.readingMore = false;
}

function pipeOnDrain(src: Dynamic, dest: Dynamic): () => void {
	return function pipeOnDrainFunctionResult(): void {
		const state: ReadableState = src._readableState;
		if (state.awaitDrainWriters === dest) state.awaitDrainWriters = null;
		else if (state.multiAwaitDrain) state.awaitDrainWriters.delete(dest);
		if ((!state.awaitDrainWriters || state.awaitDrainWriters.size === 0) && src.listenerCount("data")) src.resume();
	};
}

function updateReadableListening(self: Dynamic): void {
	const state: ReadableState = self._readableState;
	state.readableListening = self.listenerCount("readable") > 0;
	if (state.resumeScheduled && state[kPaused] === false) state.flowing = true;
	else if (self.listenerCount("data") > 0) self.resume();
	else if (!state.readableListening) state.flowing = null;
}

function nReadingNextTick(self: Dynamic): void {
	self.read(0);
}

function resumeScheduled(stream: Dynamic, state: ReadableState): void {
	if (!state.resumeScheduled) {
		state.resumeScheduled = true;
		nextTick(resumeNT, stream, state);
	}
}

function resumeNT(stream: Dynamic, state: ReadableState): void {
	if (!state.reading) stream.read(0);
	state.resumeScheduled = false;
	stream.emit("resume");
	flow(stream);
	if (state.flowing && !state.reading) stream.read(0);
}

function flow(stream: Dynamic): void {
	const state: ReadableState = stream._readableState;
	while (state.flowing && stream.read() !== null);
}

function fromList(n: number, state: ReadableState): Dynamic {
	if (state.length === 0) return null;
	let ret: Dynamic;
	if (state.objectMode) ret = state.buffer.shift();
	else if (!n || n >= state.length) {
		if (state.decoder) ret = state.buffer.join("");
		else if (state.buffer.length === 1) ret = state.buffer.first();
		else ret = state.buffer.concat(state.length);
		state.buffer.clear();
	} else {
		ret = state.buffer.consume(n, !!state.decoder);
	}
	return ret;
}

function endReadable(stream: Dynamic): void {
	const state: ReadableState = stream._readableState;
	if (!state.endEmitted && !state.endScheduled) {
		state.ended = true;
		state.endScheduled = true;
		nextTick(endReadableNT, state, stream);
	}
}

function endReadableNT(state: ReadableState, stream: Dynamic): void {
	state.endScheduled = false;
	if (!state.errored && !state.closeEmitted && !state.endEmitted && state.length === 0) {
		state.endEmitted = true;
		stream.emit("end");
		if (stream.writable && stream.allowHalfOpen === false) {
			nextTick(endWritableNT, stream);
		} else if (state.autoDestroy) {
			const wState = stream._writableState;
			const autoDestroy = !wState || (wState.autoDestroy && (wState.finished || wState.writable === false));
			if (autoDestroy) stream.destroy();
		}
	}
}

function endWritableNT(stream: Dynamic): void {
	const writable = stream.writable && !stream.writableEnded && !stream.destroyed;
	if (writable) stream.end();
}

export class Readable extends Stream {
	_readableState: ReadableState;
	declare _read: (size: number) => void;
	declare _destroy: (err: Dynamic, cb: Callback) => void;
	declare _construct: (cb: Callback) => void;
	declare _undestroy: () => void;

	constructor(options?: Dynamic) {
		super(options);
		const isDuplex = this instanceof Duplex;
		this._readableState = new ReadableState(options, this, isDuplex);
		if (options) {
			if (typeof options.read === "function") this._read = options.read;
			if (typeof options.destroy === "function") this._destroy = options.destroy;
			if (typeof options.construct === "function") this._construct = options.construct;
			if (options.signal && !isDuplex) addAbortSignalNoValidate(options.signal, this);
		}
		if (typeof this._construct === "function") {
			constructStream(this, () => {
				if (this._readableState.needReadable) maybeReadMore(this, this._readableState);
			});
		}
	}

	static from(iterable: Dynamic, opts?: Dynamic): Readable {
		return readableFrom(iterable, opts);
	}

	/** A `ReadableStream` of `streamReadable`'s chunks ([`readableToWeb`]). */
	static toWeb(streamReadable: Dynamic, options?: Dynamic): Dynamic {
		return readableToWeb(streamReadable, options);
	}

	destroy(err?: Dynamic, cb?: Callback): this {
		return destroyImpl(this, err, cb);
	}

	[EventEmitter.captureRejectionSymbol](err: Dynamic): void {
		this.destroy(err);
	}

	push(chunk: Dynamic, encoding?: string): boolean {
		return readableAddChunk(this, chunk, encoding, false);
	}

	unshift(chunk: Dynamic, encoding?: string): boolean {
		return readableAddChunk(this, chunk, encoding, true);
	}

	isPaused(): boolean {
		const state = this._readableState;
		return state[kPaused] === true || state.flowing === false;
	}

	setEncoding(enc: string): this {
		const decoder = new StringDecoder(enc);
		const state = this._readableState;
		state.decoder = decoder;
		state.encoding = decoder.encoding;
		let content = "";
		for (const data of state.buffer) content += decoder.write(data);
		state.buffer.clear();
		if (content !== "") state.buffer.push(content);
		state.length = content.length;
		return this;
	}

	read(n?: Dynamic): Dynamic {
		if (n === undefined) n = Number.NaN;
		else if (!Number.isInteger(n)) n = Number.parseInt(n, 10);
		const state = this._readableState;
		const nOrig = n;
		if (n > state.highWaterMark) state.highWaterMark = computeNewHighWaterMark(n);
		if (n !== 0) state.emittedReadable = false;
		if (n === 0 && state.needReadable && ((state.highWaterMark !== 0 ? state.length >= state.highWaterMark : state.length > 0) || state.ended)) {
			if (state.length === 0 && state.ended) endReadable(this);
			else emitReadable(this);
			return null;
		}
		n = howMuchToRead(n, state);
		if (n === 0 && state.ended) {
			if (state.length === 0) endReadable(this);
			return null;
		}
		let doRead = state.needReadable;
		if (state.length === 0 || state.length - n < state.highWaterMark) doRead = true;
		if (state.ended || state.reading || state.destroyed || state.errored || !state.constructed) {
			doRead = false;
		} else if (doRead) {
			state.reading = true;
			state.sync = true;
			if (state.length === 0) state.needReadable = true;
			try {
				this._read(state.highWaterMark);
			} catch (err) {
				errorOrDestroy(this, err);
			}
			state.sync = false;
			if (!state.reading) n = howMuchToRead(nOrig, state);
		}
		let ret: Dynamic;
		if (n > 0) ret = fromList(n, state);
		else ret = null;
		if (ret === null) {
			state.needReadable = state.length <= state.highWaterMark;
			n = 0;
		} else {
			state.length -= n;
			if (state.multiAwaitDrain) state.awaitDrainWriters.clear();
			else state.awaitDrainWriters = null;
		}
		if (state.length === 0) {
			if (!state.ended) state.needReadable = true;
			if (nOrig !== n && state.ended) endReadable(this);
		}
		if (ret !== null && !state.errorEmitted && !state.closeEmitted) {
			state.dataEmitted = true;
			this.emit("data", ret);
		}
		return ret;
	}

	pipe(dest: Dynamic, pipeOpts?: Dynamic): Dynamic {
		const src: Dynamic = this;
		const state = this._readableState;
		if (state.pipes.length === 1 && !state.multiAwaitDrain) {
			state.multiAwaitDrain = true;
			state.awaitDrainWriters = new Set(state.awaitDrainWriters ? [state.awaitDrainWriters] : []);
		}
		state.pipes.push(dest);
		const doEnd = (!pipeOpts || pipeOpts.end !== false) && dest !== process.stdout && dest !== process.stderr;
		const endFn = doEnd ? onend : unpipe;
		if (state.endEmitted) nextTick(endFn);
		else src.once("end", endFn);
		dest.on("unpipe", onunpipe);
		function onunpipe(readable: Dynamic, unpipeInfo: Dynamic): void {
			if (readable === src && unpipeInfo && unpipeInfo.hasUnpiped === false) {
				unpipeInfo.hasUnpiped = true;
				cleanup();
			}
		}
		function onend(): void {
			dest.end();
		}
		let ondrain: (() => void) | undefined;
		let cleanedUp = false;
		function cleanup(): void {
			dest.removeListener("close", onclose);
			dest.removeListener("finish", onfinish);
			if (ondrain) dest.removeListener("drain", ondrain);
			dest.removeListener("error", onerror);
			dest.removeListener("unpipe", onunpipe);
			src.removeListener("end", onend);
			src.removeListener("end", unpipe);
			src.removeListener("data", ondata);
			cleanedUp = true;
			if (ondrain && state.awaitDrainWriters && (!dest._writableState || dest._writableState.needDrain)) ondrain();
		}
		function pause(): void {
			if (!cleanedUp) {
				if (state.pipes.length === 1 && state.pipes[0] === dest) {
					state.awaitDrainWriters = dest;
					state.multiAwaitDrain = false;
				} else if (state.pipes.length > 1 && state.pipes.includes(dest)) {
					state.awaitDrainWriters.add(dest);
				}
				src.pause();
			}
			if (!ondrain) {
				ondrain = pipeOnDrain(src, dest);
				dest.on("drain", ondrain);
			}
		}
		src.on("data", ondata);
		function ondata(chunk: Dynamic): void {
			const ret = dest.write(chunk);
			if (ret === false) pause();
		}
		function onerror(er: Dynamic): void {
			unpipe();
			dest.removeListener("error", onerror);
			if (dest.listenerCount("error") === 0) {
				const s = dest._writableState || dest._readableState;
				if (s && !s.errorEmitted) errorOrDestroy(dest, er);
				else dest.emit("error", er);
			}
		}
		prependListener(dest, "error", onerror);
		function onclose(): void {
			dest.removeListener("finish", onfinish);
			unpipe();
		}
		dest.once("close", onclose);
		function onfinish(): void {
			dest.removeListener("close", onclose);
			unpipe();
		}
		dest.once("finish", onfinish);
		function unpipe(): void {
			src.unpipe(dest);
		}
		dest.emit("pipe", src);
		if (dest.writableNeedDrain === true) pause();
		else if (!state.flowing) src.resume();
		return dest;
	}

	unpipe(dest?: Dynamic): this {
		const state = this._readableState;
		const unpipeInfo = { hasUnpiped: false };
		if (state.pipes.length === 0) return this;
		if (!dest) {
			const dests = state.pipes;
			state.pipes = [];
			this.pause();
			for (let i = 0; i < dests.length; i++) dests[i].emit("unpipe", this, { hasUnpiped: false });
			return this;
		}
		const index = state.pipes.indexOf(dest);
		if (index === -1) return this;
		state.pipes.splice(index, 1);
		if (state.pipes.length === 0) this.pause();
		dest.emit("unpipe", this, unpipeInfo);
		return this;
	}

	removeAllListeners(ev?: Dynamic): this {
		const res = ev === undefined ? super.removeAllListeners() : super.removeAllListeners(ev);
		if (ev === "readable" || ev === undefined) nextTick(updateReadableListening, this);
		return res;
	}

	resume(): this {
		const state = this._readableState;
		if (!state.flowing) {
			state.flowing = !state.readableListening;
			resumeScheduled(this, state);
		}
		state[kPaused] = false;
		return this;
	}

	pause(): this {
		const state = this._readableState;
		if (state.flowing !== false) {
			state.flowing = false;
			this.emit("pause");
		}
		state[kPaused] = true;
		return this;
	}

	wrap(stream: Dynamic): this {
		let paused = false;
		stream.on("data", (chunk: Dynamic) => {
			if (!this.push(chunk) && stream.pause) {
				paused = true;
				stream.pause();
			}
		});
		stream.on("end", () => this.push(null));
		stream.on("error", (err: Dynamic) => errorOrDestroy(this, err));
		stream.on("close", () => this.destroy());
		stream.on("destroy", () => this.destroy());
		this._read = () => {
			if (paused && stream.resume) {
				paused = false;
				stream.resume();
			}
		};
		return this;
	}

	[Symbol.asyncIterator](): AsyncGenerator<Dynamic> {
		return streamToAsyncIterator(this);
	}

	iterator(options?: Dynamic): AsyncGenerator<Dynamic> {
		return streamToAsyncIterator(this, options);
	}

	get readable(): boolean {
		const r = this._readableState;
		return !!r && r.readable !== false && !r.destroyed && !r.errorEmitted && !r.endEmitted;
	}

	set readable(val: boolean) {
		if (this._readableState) this._readableState.readable = !!val;
	}

	get readableDidRead(): boolean {
		return this._readableState.dataEmitted;
	}

	get readableAborted(): boolean {
		return !!(this._readableState.readable !== false && (this._readableState.destroyed || this._readableState.errored) && !this._readableState.endEmitted);
	}

	get readableHighWaterMark(): number {
		return this._readableState.highWaterMark;
	}

	get readableBuffer(): Dynamic {
		return this._readableState?.buffer;
	}

	get readableFlowing(): boolean | null {
		return this._readableState.flowing;
	}

	set readableFlowing(state: boolean | null) {
		if (this._readableState) this._readableState.flowing = state;
	}

	get readableLength(): number {
		return this._readableState.length;
	}

	get readableObjectMode(): boolean {
		return this._readableState ? this._readableState.objectMode : false;
	}

	get readableEncoding(): string | null {
		return this._readableState ? this._readableState.encoding : null;
	}

	get errored(): Dynamic {
		return this._readableState ? this._readableState.errored : null;
	}

	get closed(): boolean {
		return this._readableState ? this._readableState.closed : false;
	}

	get destroyed(): boolean {
		return this._readableState ? this._readableState.destroyed : false;
	}

	set destroyed(value: boolean) {
		if (!this._readableState) return;
		this._readableState.destroyed = value;
	}

	get readableEnded(): boolean {
		return this._readableState ? this._readableState.endEmitted : false;
	}
}

Readable.prototype._read = function (this: Dynamic, _n: number): void {
	throw methodNotImplemented("_read()");
};
Readable.prototype._destroy = function (err: Dynamic, cb: Callback): void {
	cb(err);
};
Readable.prototype._undestroy = undestroy;

async function* streamToAsyncIterator(stream: Dynamic, options?: Dynamic): AsyncGenerator<Dynamic> {
	let callback: () => void = nop;
	function next(): void {
		callback();
		callback = nop;
	}
	stream.on("readable", next);
	let error: Dynamic;
	const cleanup = eos(stream, { writable: false }, (err: Dynamic) => {
		error = err ? aggregateTwoErrors(error, err) : null;
		callback();
		callback = nop;
	});
	try {
		while (true) {
			const chunk = stream.destroyed ? null : stream.read();
			if (chunk !== null) yield chunk;
			else if (error) throw error;
			else if (error === null) return;
			else {
				const { promise, resolve } = Promise.withResolvers<void>();
				callback = resolve;
				await promise;
			}
		}
	} catch (err) {
		error = aggregateTwoErrors(error, err);
		throw error;
	} finally {
		if ((error || options?.destroyOnReturn !== false) && (error === undefined || stream._readableState.autoDestroy)) {
			destroyer(stream, null);
		} else {
			stream.off("readable", next);
			cleanup();
		}
	}
}

function readableOnDataAdded(self: Dynamic): void {
	const state: ReadableState = self._readableState;
	state.readableListening = self.listenerCount("readable") > 0;
	if (state.flowing !== false) {
		if (
			self._fastDataResume === true &&
			!state.flowing &&
			!state.readableListening &&
			state.length === 0 &&
			!state.ended &&
			self.listenerCount("resume") === 0 &&
			self._onFastResume()
		) {
			state.flowing = true;
			state[kPaused] = false;
			state.sync = false;
			return;
		}
		self.resume();
	}
}

function readableOnReadableAdded(self: Dynamic): void {
	const state: ReadableState = self._readableState;
	if (!state.endEmitted && !state.readableListening) {
		state.readableListening = state.needReadable = true;
		state.flowing = false;
		state.emittedReadable = false;
		if (state.length) emitReadable(self);
		else if (!state.reading) nextTick(nReadingNextTick, self);
	}
}

Readable.prototype.on = function on(this: Dynamic, ev: Dynamic, fn: Dynamic): Dynamic {
	const res = Stream.prototype.on.call(this, ev, fn);
	if (ev === "data") readableOnDataAdded(this);
	else if (ev === "readable") readableOnReadableAdded(this);
	return res;
};
Readable.prototype.addListener = Readable.prototype.on;

Readable.prototype.removeListener = function removeListener(this: Dynamic, ev: Dynamic, fn: Dynamic): Dynamic {
	const res = Stream.prototype.removeListener.call(this, ev, fn);
	if (ev === "readable") nextTick(updateReadableListening, this);
	return res;
};
Readable.prototype.off = Readable.prototype.removeListener;

/** `Readable.from` (lib/internal/streams/from.js). */
function readableFrom(iterable: Dynamic, opts?: Dynamic): Readable {
	if (typeof iterable === "string" || iterable instanceof Buffer) {
		return new Readable({
			objectMode: true,
			...opts,
			read(this: Readable) {
				this.push(iterable);
				this.push(null);
			},
		});
	}
	let isAsync: boolean;
	let iterator: Dynamic;
	if (iterable && iterable[Symbol.asyncIterator]) {
		isAsync = true;
		iterator = iterable[Symbol.asyncIterator]();
	} else if (iterable && iterable[Symbol.iterator]) {
		isAsync = false;
		iterator = iterable[Symbol.iterator]();
	} else {
		throw invalidArgType("iterable", ["Iterable"], iterable);
	}
	const readable = new Readable({ objectMode: true, highWaterMark: 1, ...opts });
	let reading = false;
	let isAsyncValues = false;
	readable._read = function (): void {
		if (!reading) {
			reading = true;
			if (isAsync) nextAsync();
			else if (isAsyncValues) nextSyncWithAsyncValues();
			else nextSync();
		}
	};
	readable._destroy = function (error: Dynamic, cb: Callback): void {
		close(error).then(
			() => nextTick(cb, error),
			(e: Dynamic) => nextTick(cb, e || error),
		);
	};
	async function close(error: Dynamic): Promise<void> {
		const hadError = error !== undefined && error !== null;
		const hasThrow = typeof iterator.throw === "function";
		if (hadError && hasThrow) {
			const { value, done } = await iterator.throw(error);
			await value;
			if (done) return;
		}
		if (typeof iterator.return === "function") {
			const { value } = await iterator.return();
			await value;
		}
	}
	function nextSync(): void {
		for (;;) {
			try {
				const { value, done } = iterator.next();
				if (done) {
					readable.push(null);
					return;
				}
				if (value && typeof value.then === "function") {
					return changeToAsyncValues(value);
				}
				if (value === null) {
					reading = false;
					throw errNullValues();
				}
				if (readable.push(value)) continue;
				reading = false;
			} catch (err) {
				readable.destroy(err);
			}
			break;
		}
	}
	async function changeToAsyncValues(value: Promise<Dynamic>): Promise<void> {
		isAsyncValues = true;
		try {
			const res = await value;
			if (res === null) {
				reading = false;
				throw errNullValues();
			}
			if (readable.push(res)) {
				nextSyncWithAsyncValues();
				return;
			}
			reading = false;
		} catch (err) {
			readable.destroy(err);
		}
	}
	async function nextSyncWithAsyncValues(): Promise<void> {
		for (;;) {
			try {
				const { value, done } = iterator.next();
				if (done) {
					readable.push(null);
					return;
				}
				const res = value && typeof value.then === "function" ? await value : value;
				if (res === null) {
					reading = false;
					throw errNullValues();
				}
				if (readable.push(res)) continue;
				reading = false;
			} catch (err) {
				readable.destroy(err);
			}
			break;
		}
	}
	async function nextAsync(): Promise<void> {
		for (;;) {
			try {
				const { value, done } = await iterator.next();
				if (done) {
					readable.push(null);
					return;
				}
				if (value === null) {
					reading = false;
					throw errNullValues();
				}
				if (readable.push(value)) continue;
				reading = false;
			} catch (err) {
				readable.destroy(err);
			}
			break;
		}
	}
	return readable;
}

// ---------------------------------------------------------------------------------------
// Writable (lib/internal/streams/writable.js).
// ---------------------------------------------------------------------------------------

interface Buffered {
	chunk: Dynamic;
	encoding: string;
	callback: Callback;
}

export class WritableState {
	objectMode: boolean;
	highWaterMark: number;
	finalCalled = false;
	needDrain = false;
	ending = false;
	ended = false;
	finished = false;
	destroyed = false;
	decodeStrings: boolean;
	defaultEncoding: string;
	length = 0;
	writing = false;
	corked = 0;
	sync = true;
	bufferProcessing = false;
	_onwrite: ((er?: Dynamic) => void) | null = null;
	_stream: Dynamic;
	writecb: Callback | null = null;
	writelen = 0;
	afterWriteTickInfo: Dynamic = null;
	buffered: (Buffered | null)[] = [];
	bufferedIndex = 0;
	allBuffers = true;
	allNoop = true;
	pendingcb = 0;
	constructed = true;
	prefinished = false;
	errorEmitted = false;
	emitClose: boolean;
	autoDestroy: boolean;
	errored: Dynamic = null;
	closed = false;
	closeEmitted = false;
	writable?: boolean;
	[kOnFinished]: Callback[] = [];

	constructor(options: Dynamic, stream: Dynamic, isDuplex?: boolean) {
		this._stream = stream;
		if (options === undefined) {
			this.objectMode = false;
			this.highWaterMark = defaultHighWaterMark;
			this.decodeStrings = true;
			this.defaultEncoding = "utf8";
			this.emitClose = true;
			this.autoDestroy = true;
			return;
		}
		if (typeof isDuplex !== "boolean") isDuplex = stream instanceof Duplex;
		this.objectMode = !!options?.objectMode;
		if (isDuplex) this.objectMode = this.objectMode || !!options?.writableObjectMode;
		this.highWaterMark = getHighWaterMark(options, "writableHighWaterMark", isDuplex, this.objectMode);
		this.decodeStrings = !(options?.decodeStrings === false);
		const encoding = options?.defaultEncoding;
		if (encoding == null) this.defaultEncoding = "utf8";
		else if (encoding === "utf8" || encoding === "latin1" || encoding === "ascii" || encoding === "binary" || encoding === "hex" || encoding === "base64" || encoding === "utf16le" || encoding === "ucs2" || encoding === "base64url") this.defaultEncoding = encoding;
		else if (Buffer.isEncoding(encoding)) this.defaultEncoding = String(encoding).toLowerCase() === "utf-8" ? "utf8" : String(encoding).toLowerCase();
		else throw unknownEncoding(encoding);
		this.emitClose = !options || options.emitClose !== false;
		this.autoDestroy = !options || options.autoDestroy !== false;
	}

	get onwrite(): (er?: Dynamic) => void {
		let fn = this._onwrite;
		if (fn === null) {
			const stream = this._stream;
			fn = (er?: Dynamic) => onwrite(stream, er);
			this._onwrite = fn;
		}
		return fn;
	}

	set onwrite(fn: (er?: Dynamic) => void) {
		this._onwrite = fn;
	}

	getBuffer(): Dynamic[] {
		return this.buffered.slice(this.bufferedIndex);
	}

	get bufferedRequestCount(): number {
		return this.buffered.length - this.bufferedIndex;
	}
}

function resetBuffer(state: WritableState): void {
	state.buffered = [];
	state.bufferedIndex = 0;
	state.allBuffers = true;
	state.allNoop = true;
}

function writeImpl(stream: Dynamic, chunk: Dynamic, encoding: Dynamic, cb?: Dynamic): Dynamic {
	const state: WritableState = stream._writableState;
	if (typeof encoding === "function") {
		cb = encoding;
		encoding = state.defaultEncoding;
	} else {
		if (!encoding) encoding = state.defaultEncoding;
		else if (
			encoding !== "buffer" &&
			encoding !== "utf8" &&
			encoding !== "latin1" &&
			encoding !== "ascii" &&
			encoding !== "utf-8" &&
			!Buffer.isEncoding(encoding)
		) {
			throw unknownEncoding(encoding);
		}
		if (typeof cb !== "function") cb = nop;
	}
	if (chunk === null) {
		throw errNullValues();
	} else if (!state.objectMode) {
		if (typeof chunk === "string") {
			if (state.decodeStrings !== false) {
				chunk = Buffer.from(chunk, encoding);
				encoding = "buffer";
			}
		} else if (chunk instanceof Buffer) {
			encoding = "buffer";
		} else if (chunk instanceof Uint8Array) {
			chunk = new Buffer(chunk.buffer, chunk.byteOffset, chunk.byteLength);
			encoding = "buffer";
		} else {
			throw errChunkType(chunk);
		}
	}
	let err: Dynamic;
	if (state.ending) err = errWriteAfterEnd();
	else if (state.destroyed) err = errDestroyed("write");
	if (err) {
		nextTick(cb, err);
		errorOrDestroy(stream, err, true);
		return err;
	}
	state.pendingcb++;
	return writeOrBuffer(stream, state, chunk, encoding, cb);
}

function writeOrBuffer(stream: Dynamic, state: WritableState, chunk: Dynamic, encoding: string, callback: Callback): boolean {
	const len = state.objectMode ? 1 : chunk.length;
	state.length += len;
	const ret = state.length < state.highWaterMark;
	if (!ret) state.needDrain = true;
	if (state.writing || state.corked || state.errored || !state.constructed) {
		state.buffered.push({ chunk, encoding, callback });
		if (state.allBuffers && encoding !== "buffer") state.allBuffers = false;
		if (state.allNoop && callback !== nop) state.allNoop = false;
	} else {
		state.writelen = len;
		state.writecb = callback;
		state.writing = true;
		state.sync = true;
		stream._write(chunk, encoding, state.onwrite);
		state.sync = false;
	}
	return ret && !state.errored && !state.destroyed;
}

function doWrite(stream: Dynamic, state: WritableState, writev: boolean, len: number, chunk: Dynamic, encoding: string, cb: Callback): void {
	state.writelen = len;
	state.writecb = cb;
	state.writing = true;
	state.sync = true;
	if (state.destroyed) state.onwrite(errDestroyed("write"));
	else if (writev) stream._writev(chunk, state.onwrite);
	else stream._write(chunk, encoding, state.onwrite);
	state.sync = false;
}

function onwriteError(stream: Dynamic, state: WritableState, er: Dynamic, cb: Callback): void {
	--state.pendingcb;
	cb(er);
	errorBuffer(state);
	errorOrDestroy(stream, er);
}

function onwrite(stream: Dynamic, er?: Dynamic): void {
	const state: WritableState = stream._writableState;
	const sync = state.sync;
	const cb = state.writecb;
	if (typeof cb !== "function") {
		errorOrDestroy(stream, errMultipleCallback());
		return;
	}
	state.writing = false;
	state.writecb = null;
	state.length -= state.writelen;
	state.writelen = 0;
	if (er) {
		if (!state.errored) state.errored = er;
		if (stream._readableState && !stream._readableState.errored) stream._readableState.errored = er;
		if (sync) nextTick(onwriteError, stream, state, er, cb);
		else onwriteError(stream, state, er, cb);
	} else {
		if (state.buffered.length > state.bufferedIndex) clearBuffer(stream, state);
		if (sync) {
			if (state.afterWriteTickInfo !== null && state.afterWriteTickInfo.cb === cb) {
				state.afterWriteTickInfo.count++;
			} else {
				state.afterWriteTickInfo = { count: 1, cb, stream, state };
				nextTick(afterWriteTick, state.afterWriteTickInfo);
			}
		} else {
			afterWrite(stream, state, 1, cb);
		}
	}
}

function afterWriteTick(info: Dynamic): void {
	info.state.afterWriteTickInfo = null;
	afterWrite(info.stream, info.state, info.count, info.cb);
}

function afterWrite(stream: Dynamic, state: WritableState, count: number, cb: Callback): void {
	const needDrain = !state.ending && !stream.destroyed && state.length === 0 && state.needDrain;
	if (needDrain) {
		state.needDrain = false;
		stream.emit("drain");
	}
	if (cb === nop) {
		state.pendingcb -= count;
	} else {
		while (count-- > 0) {
			state.pendingcb--;
			cb(null);
		}
	}
	if (state.destroyed) errorBuffer(state);
	if (state.ending) finishMaybe(stream, state, true);
}

function errorBuffer(state: WritableState): void {
	if (state.writing) return;
	for (let n = state.bufferedIndex; n < state.buffered.length; ++n) {
		const entry = state.buffered[n] as Buffered;
		const len = state.objectMode ? 1 : entry.chunk.length;
		state.length -= len;
		entry.callback(state.errored ?? errDestroyed("write"));
	}
	if (state[kOnFinished].length !== 0) {
		const onfinishCallbacks = state[kOnFinished].splice(0);
		for (let i = 0; i < onfinishCallbacks.length; i++) onfinishCallbacks[i](state.errored ?? errDestroyed("end"));
	}
	resetBuffer(state);
}

function clearBuffer(stream: Dynamic, state: WritableState): void {
	if (state.corked || state.bufferProcessing || state.destroyed || !state.constructed) return;
	const { buffered, bufferedIndex, objectMode } = state;
	const bufferedLength = buffered.length - bufferedIndex;
	if (!bufferedLength) return;
	let i = bufferedIndex;
	state.bufferProcessing = true;
	if (bufferedLength > 1 && stream._writev) {
		state.pendingcb -= bufferedLength - 1;
		const start = i;
		const callback = state.allNoop
			? nop
			: (err: Dynamic) => {
					for (let n = start; n < buffered.length; ++n) (buffered[n] as Buffered).callback(err);
				};
		const chunks: Dynamic = state.allNoop && i === 0 ? buffered : buffered.slice(i);
		chunks.allBuffers = state.allBuffers;
		doWrite(stream, state, true, state.length, chunks, "", callback);
		resetBuffer(state);
	} else {
		do {
			const { chunk, encoding, callback } = buffered[i] as Buffered;
			buffered[i++] = null;
			const len = objectMode ? 1 : chunk.length;
			doWrite(stream, state, false, len, chunk, encoding, callback);
		} while (i < buffered.length && !state.writing);
		if (i === buffered.length) {
			resetBuffer(state);
		} else if (i > 256) {
			buffered.splice(0, i);
			state.bufferedIndex = 0;
		} else {
			state.bufferedIndex = i;
		}
	}
	state.bufferProcessing = false;
}

function needFinish(state: WritableState): boolean {
	return (
		state.ending &&
		!state.destroyed &&
		state.constructed &&
		state.length === 0 &&
		!state.errored &&
		state.buffered.length === 0 &&
		!state.finished &&
		!state.writing &&
		!state.errorEmitted &&
		!state.closeEmitted
	);
}

function callFinal(stream: Dynamic, state: WritableState): void {
	let called = false;
	function onFinish(err?: Dynamic): void {
		if (called) {
			errorOrDestroy(stream, err ?? errMultipleCallback());
			return;
		}
		called = true;
		state.pendingcb--;
		if (err) {
			const onfinishCallbacks = state[kOnFinished].splice(0);
			for (let i = 0; i < onfinishCallbacks.length; i++) onfinishCallbacks[i](err);
			errorOrDestroy(stream, err, state.sync);
		} else if (needFinish(state)) {
			state.prefinished = true;
			stream.emit("prefinish");
			state.pendingcb++;
			nextTick(finish, stream, state);
		}
	}
	state.sync = true;
	state.pendingcb++;
	try {
		stream._final(onFinish);
	} catch (err) {
		onFinish(err);
	}
	state.sync = false;
}

function prefinish(stream: Dynamic, state: WritableState): void {
	if (!state.prefinished && !state.finalCalled) {
		if (typeof stream._final === "function" && !state.destroyed) {
			state.finalCalled = true;
			callFinal(stream, state);
		} else {
			state.prefinished = true;
			stream.emit("prefinish");
		}
	}
}

function finishMaybe(stream: Dynamic, state: WritableState, sync?: boolean): void {
	if (needFinish(state)) {
		prefinish(stream, state);
		if (state.pendingcb === 0) {
			if (sync) {
				state.pendingcb++;
				nextTick(
					(s: Dynamic, st: WritableState) => {
						if (needFinish(st)) finish(s, st);
						else st.pendingcb--;
					},
					stream,
					state,
				);
			} else if (needFinish(state)) {
				state.pendingcb++;
				finish(stream, state);
			}
		}
	}
}

function finish(stream: Dynamic, state: WritableState): void {
	state.pendingcb--;
	state.finished = true;
	if (state[kOnFinished].length !== 0) {
		const onfinishCallbacks = state[kOnFinished].splice(0);
		for (let i = 0; i < onfinishCallbacks.length; i++) onfinishCallbacks[i](null);
	}
	stream.emit("finish");
	if (state.autoDestroy) {
		const rState = stream._readableState;
		const autoDestroy = !rState || (rState.autoDestroy && (rState.endEmitted || rState.readable === false));
		if (autoDestroy) stream.destroy();
	}
}

/**
 * The Writable methods and accessors, shared by `Writable` and `Duplex` (a mixin: x2's class
 * prototypes take methods but not accessors from `Object.defineProperty`).
 */
function WritableMixin<T extends new (...args: Dynamic[]) => Dynamic>(Base: T) {
	return class extends Base {
		write(chunk: Dynamic, encoding?: Dynamic, cb?: Callback): boolean {
			return writeImpl(this, chunk, encoding, cb) === true;
		}

		cork(): void {
			this._writableState.corked++;
		}

		uncork(): void {
			const state: WritableState = this._writableState;
			if (state.corked) {
				state.corked--;
				if (!state.writing) clearBuffer(this, state);
			}
		}

		setDefaultEncoding(encoding: Dynamic): this {
			if (typeof encoding === "string") encoding = encoding.toLowerCase();
			if (!Buffer.isEncoding(encoding)) throw unknownEncoding(encoding);
			this._writableState.defaultEncoding = encoding === "utf-8" ? "utf8" : encoding;
			return this;
		}

		end(chunk?: Dynamic, encoding?: Dynamic, cb?: Callback): this {
			const state: WritableState = this._writableState;
			if (typeof chunk === "function") {
				cb = chunk;
				chunk = null;
				encoding = null;
			} else if (typeof encoding === "function") {
				cb = encoding;
				encoding = null;
			}
			let err: Dynamic;
			if (chunk !== null && chunk !== undefined) {
				const ret = writeImpl(this, chunk, encoding);
				if (ret instanceof Error) err = ret;
			}
			if (state.corked) {
				state.corked = 1;
				this.uncork();
			}
			if (err) {
				// The write's error was already emitted.
			} else if (!state.errored && !state.ending) {
				state.ending = true;
				finishMaybe(this, state, true);
				state.ended = true;
			} else if (state.finished) {
				err = errAlreadyFinished("end");
			} else if (state.destroyed) {
				err = errDestroyed("end");
			}
			if (typeof cb === "function") {
				if (err || state.finished) nextTick(cb, err);
				else state[kOnFinished].push(cb);
			}
			return this;
		}

		get writable(): boolean {
			const w = this._writableState;
			return !!w && w.writable !== false && !w.destroyed && !w.errored && !w.ending && !w.ended;
		}

		set writable(val: boolean) {
			if (this._writableState) this._writableState.writable = !!val;
		}

		get writableFinished(): boolean {
			return this._writableState ? this._writableState.finished : false;
		}

		get writableObjectMode(): boolean {
			return this._writableState ? this._writableState.objectMode : false;
		}

		get writableBuffer(): Dynamic {
			return this._writableState && this._writableState.getBuffer();
		}

		get writableEnded(): boolean {
			return this._writableState ? this._writableState.ending : false;
		}

		get writableNeedDrain(): boolean {
			const wState = this._writableState;
			if (!wState) return false;
			return !wState.destroyed && !wState.ending && wState.needDrain;
		}

		get writableHighWaterMark(): number {
			return this._writableState && this._writableState.highWaterMark;
		}

		get writableCorked(): number {
			return this._writableState ? this._writableState.corked : 0;
		}

		get writableLength(): number {
			return this._writableState && this._writableState.length;
		}

		get writableErrored(): Dynamic {
			return this._writableState ? this._writableState.errored : null;
		}

		get writableAborted(): boolean {
			return !!(this._writableState.writable !== false && (this._writableState.destroyed || this._writableState.errored) && !this._writableState.finished);
		}
	};
}

export class Writable extends WritableMixin(Stream) {
	_writableState: WritableState;
	declare _write: (chunk: Dynamic, encoding: string, cb: Callback) => void;
	declare _writev: ((chunks: Dynamic[], cb: Callback) => void) | null;
	declare _final: (cb: Callback) => void;
	declare _destroy: (err: Dynamic, cb: Callback) => void;
	declare _construct: (cb: Callback) => void;
	declare _undestroy: () => void;
	declare write: (chunk: Dynamic, encoding?: Dynamic, cb?: Callback) => boolean;
	declare end: (chunk?: Dynamic, encoding?: Dynamic, cb?: Callback) => this;
	declare cork: () => void;
	declare uncork: () => void;
	declare setDefaultEncoding: (encoding: string) => this;
	declare readonly writable: boolean;
	declare readonly writableEnded: boolean;
	declare readonly writableFinished: boolean;
	declare readonly writableLength: number;
	declare readonly writableNeedDrain: boolean;

	constructor(options?: Dynamic) {
		super(options);
		this._writableState = new WritableState(options, this, false);
		applyWritableOptions(this, options);
		if (typeof this._construct === "function") {
			constructStream(this, () => {
				const state = this._writableState;
				if (!state.writing) clearBuffer(this, state);
				finishMaybe(this, state);
			});
		}
	}

	/** A `WritableStream` writing into `streamWritable` ([`writableToWeb`]). */
	static toWeb(streamWritable: Dynamic): Dynamic {
		return writableToWeb(streamWritable);
	}

	static [Symbol.hasInstance](object: Dynamic): boolean {
		if (Function.prototype[Symbol.hasInstance].call(this, object)) return true;
		if (this !== Writable) return false;
		return !!(object && object._writableState instanceof WritableState);
	}

	destroy(err?: Dynamic, cb?: Callback): this {
		const state = this._writableState;
		if (!state.destroyed && (state.bufferedIndex < state.buffered.length || state[kOnFinished].length)) nextTick(errorBuffer, state);
		return destroyImpl(this, err, cb);
	}

	[EventEmitter.captureRejectionSymbol](err: Dynamic): void {
		this.destroy(err);
	}

	pipe(): never {
		const err = codedError("ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable");
		errorOrDestroy(this, err);
		throw err;
	}

	get destroyed(): boolean {
		return this._writableState ? this._writableState.destroyed : false;
	}

	set destroyed(value: boolean) {
		if (this._writableState) this._writableState.destroyed = value;
	}

	get closed(): boolean {
		return this._writableState ? this._writableState.closed : false;
	}

	get errored(): Dynamic {
		return this._writableState ? this._writableState.errored : null;
	}
}

function applyWritableOptions(stream: Dynamic, options: Dynamic): void {
	if (!options) return;
	if (typeof options.write === "function") stream._write = options.write;
	if (typeof options.writev === "function") stream._writev = options.writev;
	if (typeof options.destroy === "function") stream._destroy = options.destroy;
	if (typeof options.final === "function") stream._final = options.final;
	if (typeof options.construct === "function") stream._construct = options.construct;
	if (options.signal) addAbortSignalNoValidate(options.signal, stream);
}

Writable.prototype._write = function (this: Dynamic, chunk: Dynamic, encoding: string, cb: Callback): void {
	if (this._writev) this._writev([{ chunk, encoding }], cb);
	else throw methodNotImplemented("_write()");
};
Writable.prototype._writev = null;
Writable.prototype._destroy = function (err: Dynamic, cb: Callback): void {
	cb(err);
};
Writable.prototype._undestroy = undestroy;

// ---------------------------------------------------------------------------------------
// Duplex, Transform, PassThrough.
// ---------------------------------------------------------------------------------------

export class Duplex extends WritableMixin(Readable) {
	_writableState: WritableState;
	allowHalfOpen: boolean;

	/** `{ readable, writable }` web streams over the two sides of `duplex` ([`duplexToWeb`]). */
	static toWeb(duplex: Dynamic, options?: Dynamic): Dynamic {
		return duplexToWeb(duplex, options);
	}

	declare _write: (chunk: Dynamic, encoding: string, cb: Callback) => void;
	declare _writev: ((chunks: Dynamic[], cb: Callback) => void) | null;
	declare _final: (cb: Callback) => void;
	declare write: (chunk: Dynamic, encoding?: Dynamic, cb?: Callback) => boolean;
	declare end: (chunk?: Dynamic, encoding?: Dynamic, cb?: Callback) => this;
	declare cork: () => void;
	declare uncork: () => void;
	declare setDefaultEncoding: (encoding: string) => this;
	declare readonly writable: boolean;
	declare readonly writableEnded: boolean;
	declare readonly writableFinished: boolean;
	declare readonly writableLength: number;
	declare readonly writableNeedDrain: boolean;

	constructor(options?: Dynamic) {
		super(options);
		this._writableState = new WritableState(options, this, true);
		if (options) {
			this.allowHalfOpen = options.allowHalfOpen !== false;
			if (options.readable === false) {
				this._readableState.readable = false;
				this._readableState.ended = true;
				this._readableState.endEmitted = true;
			}
			if (options.writable === false) {
				this._writableState.writable = false;
				this._writableState.ending = true;
				this._writableState.ended = true;
				this._writableState.finished = true;
			}
			if (typeof options.write === "function") this._write = options.write;
			if (typeof options.writev === "function") this._writev = options.writev;
			if (typeof options.final === "function") this._final = options.final;
			if (options.signal) addAbortSignalNoValidate(options.signal, this);
		} else {
			this.allowHalfOpen = true;
		}
		if (typeof this._construct === "function") {
			constructStream(this, () => {
				const state = this._writableState;
				if (!state.writing) clearBuffer(this, state);
				finishMaybe(this, state);
			});
		}
	}

	destroy(err?: Dynamic, cb?: Callback): this {
		const state = this._writableState;
		if (state && !state.destroyed && (state.bufferedIndex < state.buffered.length || state[kOnFinished].length)) nextTick(errorBuffer, state);
		return destroyImpl(this, err, cb);
	}

	get destroyed(): boolean {
		if (this._readableState === undefined || this._writableState === undefined) return false;
		return this._readableState.destroyed && this._writableState.destroyed;
	}

	set destroyed(value: boolean) {
		if (this._readableState && this._writableState) {
			this._readableState.destroyed = value;
			this._writableState.destroyed = value;
		}
	}
}

Duplex.prototype._write = Writable.prototype._write;
Duplex.prototype._writev = null;

export class Transform extends Duplex {
	declare _transform: (chunk: Dynamic, encoding: string, cb: (err?: Dynamic, data?: Dynamic) => void) => void;
	declare _flush: (cb: (err?: Dynamic, data?: Dynamic) => void) => void;
	[kCallback]: Callback | null = null;

	constructor(options?: Dynamic) {
		super(options);
		this._readableState.sync = false;
		if (options) {
			if (typeof options.transform === "function") this._transform = options.transform;
			if (typeof options.flush === "function") this._flush = options.flush;
		}
		this.on("prefinish", transformPrefinish);
	}
}

function transformFinal(this: Dynamic, cb?: Callback): void {
	if (typeof this._flush === "function" && !this.destroyed) {
		this._flush((er: Dynamic, data: Dynamic) => {
			if (er) {
				if (cb) cb(er);
				else this.destroy(er);
				return;
			}
			if (data != null) this.push(data);
			this.push(null);
			if (cb) cb();
		});
	} else {
		this.push(null);
		if (cb) cb();
	}
}

function transformPrefinish(this: Dynamic): void {
	if (this._final !== transformFinal) transformFinal.call(this);
}

Transform.prototype._final = transformFinal;
Transform.prototype._transform = function (): void {
	throw methodNotImplemented("_transform()");
};
Transform.prototype._write = function (this: Dynamic, chunk: Dynamic, encoding: string, callback: Callback): void {
	const rState = this._readableState;
	const wState = this._writableState;
	const length = rState.length;
	this._transform(chunk, encoding, (err: Dynamic, val: Dynamic) => {
		if (err) {
			callback(err);
			return;
		}
		if (val != null) this.push(val);
		if (rState.ended) nextTick(callback);
		else if (wState.ended || length === rState.length || rState.length < rState.highWaterMark) callback();
		else this[kCallback] = callback;
	});
};
Transform.prototype._read = function (this: Dynamic): void {
	if (this[kCallback]) {
		const callback = this[kCallback];
		this[kCallback] = null;
		callback();
	}
};

export class PassThrough extends Transform {}
PassThrough.prototype._transform = function (chunk: Dynamic, _encoding: string, cb: (err?: Dynamic, data?: Dynamic) => void): void {
	cb(null, chunk);
};

// ---------------------------------------------------------------------------------------
// addAbortSignal, finished (lib/internal/streams/end-of-stream.js).
// ---------------------------------------------------------------------------------------

function addAbortSignalNoValidate(signal: Dynamic, stream: Dynamic): Dynamic {
	if (typeof signal !== "object" || !("aborted" in signal)) return stream;
	const onAbort = () => stream.destroy(new AbortError(undefined, { cause: signal.reason }));
	if (signal.aborted) onAbort();
	else {
		signal.addEventListener("abort", onAbort, { once: true });
		eos(stream, () => signal.removeEventListener("abort", onAbort));
	}
	return stream;
}

export function addAbortSignal(signal: Dynamic, stream: Dynamic): Dynamic {
	if (!signal || typeof signal !== "object" || !("aborted" in signal)) throw invalidArgType("signal", "AbortSignal", signal);
	if (!isNodeStream(stream)) throw invalidArgType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
	return addAbortSignalNoValidate(signal, stream);
}

function once(callback: Dynamic): Dynamic {
	let called = false;
	return function (this: Dynamic, ...args: Dynamic[]) {
		if (called) return;
		called = true;
		return callback.apply(this, args);
	};
}

/** `finished(stream[, options], callback)`: calls back once the stream ended, finished, errored or closed early. */
function eos(stream: Dynamic, options: Dynamic, callback?: Dynamic): () => void {
	if (callback === undefined) {
		callback = options;
		options = {};
	} else if (options == null) {
		options = {};
	}
	if (typeof callback !== "function") throw invalidArgType("callback", "function", callback);
	callback = once(callback);
	if (!isNodeStream(stream)) throw invalidArgType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
	const readable = options.readable ?? isReadableNodeStream(stream);
	const writable = options.writable ?? isWritableNodeStream(stream);
	const wState = stream._writableState;
	const rState = stream._readableState;
	const onlegacyfinish = () => {
		if (!stream.writable) onfinish();
	};
	let emitsClose = willEmitClose(stream) && isReadableNodeStream(stream) === readable && isWritableNodeStream(stream) === writable;
	let writableFinished = isWritableFinished(stream, false);
	const onfinish = () => {
		writableFinished = true;
		if (stream.destroyed) emitsClose = false;
		if (emitsClose && (!stream.readable || readable)) return;
		if (!readable || readableFinished) callback.call(stream);
	};
	let readableFinished = isReadableFinished(stream, false);
	const onend = () => {
		readableFinished = true;
		if (stream.destroyed) emitsClose = false;
		if (emitsClose && (!stream.writable || writable)) return;
		if (!writable || writableFinished) callback.call(stream);
	};
	const onerror = (err: Dynamic) => {
		callback.call(stream, err);
	};
	let closed = isClosed(stream);
	const onclose = () => {
		closed = true;
		const errored = isWritableErrored(stream) || isReadableErrored(stream);
		if (errored && typeof errored !== "boolean") return callback.call(stream, errored);
		if (readable && !readableFinished && isReadableNodeStream(stream, true)) {
			if (!isReadableFinished(stream, false)) return callback.call(stream, errPrematureClose());
		}
		if (writable && !writableFinished) {
			if (!isWritableFinished(stream, false)) return callback.call(stream, errPrematureClose());
		}
		callback.call(stream);
	};
	const onclosed = () => {
		closed = true;
		const errored = isWritableErrored(stream) || isReadableErrored(stream);
		if (errored && typeof errored !== "boolean") return callback.call(stream, errored);
		callback.call(stream);
	};
	const onrequest = () => {
		stream.req.on("finish", onfinish);
	};
	if (isRequest(stream)) {
		stream.on("complete", onfinish);
		if (!emitsClose) stream.on("abort", onclose);
		if (stream.req) onrequest();
		else stream.on("request", onrequest);
	} else if (writable && !wState) {
		stream.on("end", onlegacyfinish);
		stream.on("close", onlegacyfinish);
	}
	if (!emitsClose && typeof stream.aborted === "boolean") stream.on("aborted", onclose);
	stream.on("end", onend);
	stream.on("finish", onfinish);
	if (options.error !== false) stream.on("error", onerror);
	stream.on("close", onclose);
	if (closed) {
		nextTick(onclose);
	} else if (wState?.errorEmitted || rState?.errorEmitted) {
		if (!emitsClose) nextTick(onclosed);
	} else if (!readable && (!emitsClose || isReadable(stream)) && (writableFinished || isWritable(stream) === false)) {
		nextTick(onclosed);
	} else if (!writable && (!emitsClose || isWritable(stream)) && (readableFinished || isReadable(stream) === false)) {
		nextTick(onclosed);
	} else if (rState && stream.req && stream.aborted) {
		nextTick(onclosed);
	}
	const cleanup = () => {
		callback = nop;
		stream.removeListener("aborted", onclose);
		stream.removeListener("complete", onfinish);
		stream.removeListener("abort", onclose);
		stream.removeListener("request", onrequest);
		if (stream.req) stream.req.removeListener("finish", onfinish);
		stream.removeListener("end", onlegacyfinish);
		stream.removeListener("close", onlegacyfinish);
		stream.removeListener("finish", onfinish);
		stream.removeListener("end", onend);
		stream.removeListener("error", onerror);
		stream.removeListener("close", onclose);
	};
	if (options.signal && !closed) {
		const signal = options.signal;
		const abort = () => {
			const endCallback = callback;
			cleanup();
			endCallback.call(stream, new AbortError(undefined, { cause: signal.reason }));
		};
		if (signal.aborted) {
			nextTick(abort);
		} else {
			signal.addEventListener("abort", abort, { once: true });
			const originalCallback = callback;
			callback = once((...args: Dynamic[]) => {
				signal.removeEventListener("abort", abort);
				originalCallback.apply(stream, args);
			});
		}
	}
	return cleanup;
}

export { eos as finished };

function finishedPromise(stream: Dynamic, opts?: Dynamic): Promise<void> {
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	eos(stream, opts, (err: Dynamic) => {
		if (err) reject(err);
		else resolve();
	});
	return promise;
}

// ---------------------------------------------------------------------------------------
// pipeline (lib/internal/streams/pipeline.js).
// ---------------------------------------------------------------------------------------

function pipelineDestroyer(stream: Dynamic, reading: boolean, writing: boolean): { destroy: (err: Dynamic) => void; cleanup: () => void } {
	let done = false;
	stream.on("close", () => {
		done = true;
	});
	const cleanup = eos(stream, { readable: reading, writable: writing }, (err: Dynamic) => {
		done = !err;
	});
	return {
		destroy: (err: Dynamic) => {
			if (done) return;
			done = true;
			destroyer(stream, err || errDestroyed("pipe"));
		},
		cleanup,
	};
}

function makeAsyncIterable(val: Dynamic): Dynamic {
	if (isIterable(val)) return val;
	if (isReadableNodeStream(val)) return streamToAsyncIterator(val);
	throw invalidArgType("val", ["Readable", "Iterable", "AsyncIterable"], val);
}

async function pumpToNode(iterable: Dynamic, writable: Dynamic, finish: Callback, end: boolean): Promise<void> {
	let error: Dynamic;
	let onresolve: (() => void) | null = null;
	const resume = (err?: Dynamic) => {
		if (err) error = err;
		if (onresolve) {
			const callback = onresolve;
			onresolve = null;
			callback();
		}
	};
	const wait = (): Promise<void> => {
		const { promise, resolve, reject } = Promise.withResolvers<void>();
		if (error) reject(error);
		else
			onresolve = () => {
				if (error) reject(error);
				else resolve();
			};
		return promise;
	};
	writable.on("drain", resume);
	const cleanup = eos(writable, { readable: false }, resume);
	try {
		if (writable.writableNeedDrain) await wait();
		for await (const chunk of iterable) {
			if (!writable.write(chunk)) await wait();
		}
		if (end) {
			writable.end();
			await wait();
		}
		finish();
	} catch (err) {
		finish(error !== err ? aggregateTwoErrors(error, err) : err);
	} finally {
		cleanup();
		writable.off("drain", resume);
	}
}

function pipeStreams(src: Dynamic, dst: Dynamic, finish: Callback, end: boolean): () => void {
	let ended = false;
	dst.on("close", () => {
		if (!ended) finish(errPrematureClose());
	});
	src.pipe(dst, { end: false });
	if (end) {
		const endFn = () => {
			ended = true;
			dst.end();
		};
		if (isReadableFinished(src)) nextTick(endFn);
		else src.once("end", endFn);
	} else {
		// The caller keeps `dst` open: count this in place of its finish, so the pipe completes
		// once the source does.
		finish();
	}
	eos(src, { readable: true, writable: false }, (err: Dynamic) => {
		const rState = src._readableState;
		if (err && err.code === "ERR_STREAM_PREMATURE_CLOSE" && rState && rState.ended && !rState.errored && !rState.errorEmitted) {
			src.once("end", finish).once("error", finish);
		} else {
			finish(err);
		}
	});
	return eos(dst, { readable: false, writable: true }, finish);
}

function pipelineImpl(streams: Dynamic[], callback: Dynamic, opts?: Dynamic): Dynamic {
	if (streams.length === 1 && Array.isArray(streams[0])) streams = streams[0];
	if (streams.length < 2) throw missingArgs("streams");
	const signal = opts?.signal;
	const lastStreamCleanup: (() => void)[] = [];
	let error: Dynamic;
	let value: Dynamic;
	const destroys: ((err: Dynamic) => void)[] = [];
	let finishCount = 0;
	function finish(err?: Dynamic): void {
		finishImpl(err, --finishCount === 0);
	}
	function finishImpl(err: Dynamic, final: boolean): void {
		if (err && (!error || error.code === "ERR_STREAM_PREMATURE_CLOSE")) error = err;
		if (!error && !final) return;
		while (destroys.length) (destroys.shift() as (err: Dynamic) => void)(error);
		if (final) {
			if (!error) for (const cleanup of lastStreamCleanup) cleanup();
			nextTick(callback, error, value);
		}
	}
	let abortCleanup: (() => void) | undefined;
	if (signal) {
		const abort = () => finishImpl(new AbortError(undefined, { cause: signal.reason }), true);
		if (signal.aborted) nextTick(abort);
		else {
			signal.addEventListener("abort", abort, { once: true });
			abortCleanup = () => signal.removeEventListener("abort", abort);
		}
	}
	let ret: Dynamic;
	for (let i = 0; i < streams.length; i++) {
		const stream = streams[i];
		const reading = i < streams.length - 1;
		const writing = i > 0;
		const end = reading || opts?.end !== false;
		const isLastStream = i === streams.length - 1;
		if (isNodeStream(stream)) {
			if (end) {
				const { destroy, cleanup } = pipelineDestroyer(stream, reading, writing);
				destroys.push(destroy);
				if (isReadable(stream) && isLastStream) lastStreamCleanup.push(cleanup);
			}
			const onError = (err: Dynamic) => {
				if (err && err.name !== "AbortError" && err.code !== "ERR_STREAM_PREMATURE_CLOSE") finish(err);
			};
			stream.on("error", onError);
			if (isReadable(stream) && isLastStream) lastStreamCleanup.push(() => stream.removeListener("error", onError));
		}
		if (i === 0) {
			if (typeof stream === "function") {
				ret = stream({ signal });
				if (!isIterable(ret)) throw invalidReturnValue("Iterable, AsyncIterable or Stream", "source", ret);
			} else if (isIterable(stream) || isReadableNodeStream(stream)) {
				ret = stream;
			} else {
				throw invalidArgType("source", ["Stream", "Iterable", "AsyncIterable", "Function"], stream);
			}
		} else if (typeof stream === "function") {
			ret = makeAsyncIterable(ret);
			ret = stream(ret, { signal });
			if (reading) {
				if (!isIterable(ret, true)) throw invalidReturnValue("AsyncIterable", `transform[${i - 1}]`, ret);
			} else {
				const pt = new PassThrough({ objectMode: true });
				const then = ret?.then;
				if (typeof then === "function") {
					finishCount++;
					then.call(
						ret,
						(val: Dynamic) => {
							value = val;
							if (val != null) pt.write(val);
							if (end) pt.end();
							nextTick(finish);
						},
						(err: Dynamic) => {
							pt.destroy(err);
							nextTick(finish, err);
						},
					);
				} else if (isIterable(ret, true)) {
					finishCount++;
					pumpToNode(ret, pt, finish, end);
				} else {
					throw invalidReturnValue("AsyncIterable or Promise", "destination", ret);
				}
				ret = pt;
				const { destroy, cleanup } = pipelineDestroyer(ret, false, true);
				destroys.push(destroy);
				if (isLastStream) lastStreamCleanup.push(cleanup);
			}
		} else if (isNodeStream(stream)) {
			if (isReadableNodeStream(ret)) {
				finishCount += 2;
				const cleanup = pipeStreams(ret, stream, finish, end);
				if (isReadable(stream) && isLastStream) lastStreamCleanup.push(cleanup);
			} else if (isIterable(ret)) {
				finishCount++;
				pumpToNode(ret, stream, finish, end);
			} else {
				throw invalidArgType("val", ["Readable", "Iterable", "AsyncIterable"], ret);
			}
			ret = stream;
		} else {
			throw invalidArgType("streams", ["Stream", "Function"], stream);
		}
	}
	if (abortCleanup) {
		const cleanup = abortCleanup;
		lastStreamCleanup.push(cleanup);
	}
	return ret;
}

/** `pipeline(...streams, callback)`: pipes the streams together and calls back once all finished or one failed. */
export function pipeline(...streams: Dynamic[]): Dynamic {
	const callback = streams.pop();
	if (typeof callback !== "function") throw invalidArgType("streams[stream.length - 1]", "function", callback);
	return pipelineImpl(streams, once(callback));
}

function pipelinePromise(...streams: Dynamic[]): Promise<Dynamic> {
	const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
	let opts: Dynamic;
	const last = streams[streams.length - 1];
	if (last && typeof last === "object" && !isNodeStream(last) && !isIterable(last)) opts = streams.pop();
	pipelineImpl(
		streams,
		(err: Dynamic, value: Dynamic) => {
			if (err) reject(err);
			else resolve(value);
		},
		opts,
	);
	return promise;
}

// ── Web stream adapters (lib/internal/webstreams/adapters.js) ─────────────────────────────

/** zlib result codes that are failures: Node's negative codes and `Z_NEED_DICT`. */
const ZLIB_FAILURES = new Set(["Z_NEED_DICT", "Z_ERRNO", "Z_STREAM_ERROR", "Z_DATA_ERROR", "Z_MEM_ERROR", "Z_BUF_ERROR", "Z_VERSION_ERROR"]);
/** Set on a stream once an adapter swallows its late `'error'` events. */
const kErrorSentinelAttached = Symbol("kErrorSentinelAttached");

/** A premature close becomes an `AbortError`; a zlib or Brotli (`ERR__ERROR_…`) failure a `TypeError` keeping its code. */
function handleKnownInternalErrors(cause: Dynamic): Dynamic {
	const code = cause?.code;
	if (code === "ERR_STREAM_PREMATURE_CLOSE") return new AbortError(undefined, { cause });
	if (ZLIB_FAILURES.has(code) || (typeof code === "string" && code.startsWith("ERR__ERROR_"))) {
		const error: Dynamic = new TypeError(undefined, { cause });
		error.code = code;
		return error;
	}
	return cause;
}

/**
 * `Readable.toWeb(streamReadable[, { strategy, type }])`: a `ReadableStream` the stream's
 * `'data'` feeds, pausing the stream while the queue is full and resuming it on `pull`;
 * the stream's end closes it, its error errors it, `cancel` destroys the stream. A
 * destroyed or ended stream gives an already closed one.
 */
function readableToWeb(streamReadable: Dynamic, options: Dynamic = {}): Dynamic {
	if (typeof streamReadable?._readableState !== "object") {
		throw invalidArgType("streamReadable", "stream.Readable", streamReadable);
	}
	validateObject(options, "options");
	if (options.type !== undefined) validateOneOf(options.type, "options.type", ["bytes", undefined]);
	const isBYOB = options.type === "bytes";
	let controller: Dynamic;
	let wasCanceled = false;
	let strategy: Dynamic;
	const underlyingSource: Dynamic = {
		type: isBYOB ? "bytes" : undefined,
		start(c: Dynamic) {
			controller = c;
		},
		cancel(reason: Dynamic) {
			wasCanceled = true;
			destroyer(streamReadable, reason);
		},
	};
	const readable = isReadable(streamReadable);
	const objectMode = streamReadable.readableObjectMode;
	if (readable) {
		underlyingSource.pull = () => {
			streamReadable.resume();
		};
		const highWaterMark = streamReadable.readableHighWaterMark;
		strategy = isBYOB
			? { highWaterMark }
			: (options.strategy ?? new (objectMode ? CountQueuingStrategy : ByteLengthQueuingStrategy)({ highWaterMark }));
	}
	const readableStream = new ReadableStream(underlyingSource, strategy);
	// A Duplex's readable side completes without waiting for a half-open writable side.
	let cleanup = nop;
	cleanup = eos(streamReadable, { writable: false }, (error: Dynamic) => {
		error = handleKnownInternalErrors(error);
		cleanup();
		if (!(kErrorSentinelAttached in streamReadable)) {
			// Legacy streams may emit `'error'` again after `finished` called back.
			streamReadable.on("error", nop);
			streamReadable[kErrorSentinelAttached] = true;
		}
		if (wasCanceled) return;
		wasCanceled = true;
		if (error) {
			controller.error(error);
			return;
		}
		controller.close();
		if (isBYOB) controller.byobRequest?.respond(0);
	});
	if (wasCanceled) {
		cleanup();
	} else if (readable) {
		streamReadable.pause();
		streamReadable.on("data", (chunk: Dynamic) => {
			if (wasCanceled) return;
			// Copy a Buffer to detach it from the pool.
			if (Buffer.isBuffer(chunk) && !objectMode) chunk = new Uint8Array(chunk);
			controller.enqueue(chunk);
			if (controller.desiredSize <= 0) streamReadable.pause();
		});
	}
	return readableStream;
}

/**
 * `Writable.toWeb(streamWritable)`: a `WritableStream` whose writes go to `write`, waiting
 * for `'drain'` while the stream needs it; `close` ends the stream and settles on its
 * `finished`, `abort` destroys it. A destroyed or ended stream gives an already closed one.
 */
function writableToWeb(streamWritable: Dynamic): Dynamic {
	// Also an `http.OutgoingMessage`, which is not a `Writable`.
	if (!streamWritable || typeof streamWritable.write !== "function" || typeof streamWritable.on !== "function") {
		throw invalidArgType("streamWritable", "stream.Writable", streamWritable);
	}
	if (isDestroyed(streamWritable) || !isWritable(streamWritable)) {
		const writable = new WritableStream();
		writable.close();
		return writable;
	}
	const highWaterMark = streamWritable.writableHighWaterMark;
	const strategy = streamWritable.writableObjectMode
		? new CountQueuingStrategy({ highWaterMark })
		: { highWaterMark, size: (chunk: Dynamic) => chunk?.byteLength ?? chunk?.length ?? 1 };
	let controller: Dynamic;
	let backpressure: PromiseWithResolvers<void> | undefined;
	let closed: PromiseWithResolvers<void> | undefined;
	const cleanup = eos(streamWritable, (error: Dynamic) => {
		error = handleKnownInternalErrors(error);
		cleanup();
		// Legacy streams may emit `'error'` again after `finished` called back.
		streamWritable.on("error", nop);
		if (error != null) {
			backpressure?.reject(error);
			// An error after `close` began rejects that close.
			if (closed !== undefined) {
				closed.reject(error);
				closed = undefined;
			}
			controller?.error(error);
			controller = undefined;
			return;
		}
		if (closed !== undefined) {
			closed.resolve();
			closed = undefined;
			return;
		}
		controller?.error(new AbortError());
		controller = undefined;
	});
	streamWritable.on("drain", () => backpressure?.resolve());
	return new WritableStream(
		{
			start(c: Dynamic) {
				controller = c;
			},
			write(chunk: Dynamic) {
				if (!streamWritable.writableObjectMode && (chunk instanceof ArrayBuffer || chunk instanceof SharedArrayBuffer)) {
					chunk = new Uint8Array(chunk);
				}
				if (streamWritable.writableNeedDrain || !streamWritable.write(chunk)) {
					backpressure = Promise.withResolvers<void>();
					if (!streamWritable.writableNeedDrain) backpressure.resolve();
					return backpressure.promise.finally(() => {
						backpressure = undefined;
					});
				}
			},
			abort(reason: Dynamic) {
				destroyer(streamWritable, reason);
			},
			close() {
				if (closed === undefined && !isWritableEnded(streamWritable)) {
					closed = Promise.withResolvers<void>();
					streamWritable.end();
					return closed.promise;
				}
				controller = undefined;
				return Promise.resolve();
			},
		},
		strategy,
	);
}

/**
 * `Duplex.toWeb(duplex[, { readableType }])`: `{ readable, writable }` over the duplex's two
 * sides ([`readableToWeb`], [`writableToWeb`]); a side the duplex lacks is already closed.
 */
function duplexToWeb(duplex: Dynamic, options: Dynamic = {}): Dynamic {
	if (typeof duplex?._writableState !== "object" || typeof duplex?._readableState !== "object") {
		throw invalidArgType("duplex", "stream.Duplex", duplex);
	}
	validateObject(options, "options");
	// `type` is the deprecated alias of `readableType`.
	const readableOptions = { type: options.readableType ?? options.type };
	if (isDestroyed(duplex)) {
		const writable = new WritableStream();
		const readable = new ReadableStream({ type: readableOptions.type });
		writable.close();
		readable.cancel();
		return { readable, writable };
	}
	const writable = isWritable(duplex) ? writableToWeb(duplex) : new WritableStream();
	if (!isWritable(duplex)) writable.close();
	const readable = isReadable(duplex) ? readableToWeb(duplex, readableOptions) : new ReadableStream({ type: readableOptions.type });
	if (!isReadable(duplex)) readable.cancel();
	return { writable, readable };
}

/** `stream.destroy(stream, err)`. */
function destroyStream(stream: Dynamic, err?: Dynamic): void {
	destroyer(stream, err);
}

export const promises = { pipeline: pipelinePromise, finished: finishedPromise };

const exported: Dynamic = Stream;
Object.assign(exported, {
	Stream,
	Readable,
	Writable,
	Duplex,
	Transform,
	PassThrough,
	pipeline,
	finished: eos,
	addAbortSignal,
	destroy: destroyStream,
	isDestroyed,
	isDisturbed,
	isErrored,
	isReadable,
	isWritable,
	getDefaultHighWaterMark,
	setDefaultHighWaterMark,
	promises,
	_isUint8Array: (value: unknown) => value instanceof Uint8Array,
	_isArrayBufferView: ArrayBuffer.isView,
	_uint8ArrayToBuffer: (chunk: Uint8Array) => new Buffer(chunk.buffer, chunk.byteOffset, chunk.byteLength),
});

export { destroyStream as destroy };
export default exported;
