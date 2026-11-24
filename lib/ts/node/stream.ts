// node:stream — Node's stream classes and helpers (lib/stream.js and lib/internal/streams/*.js
// at v26).
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// The classes (`Stream`, `Readable`, `Writable`, `Duplex`, `Transform`, `PassThrough`), their
// state records, `finished`, `addAbortSignal`, `destroy` and the predicates are natives
// (internal:node/stream, ADR 0200). This module adds what promises, async generators and
// WHATWG streams make: async iteration, `Readable.from`, `Readable.wrap`, `pipeline`,
// `stream/promises`, `Symbol.asyncDispose` and the web adapters (`Readable.toWeb`,
// `Writable.toWeb`, `Duplex.toWeb`). x2 differences: no `compose`, `duplexPair`, iterator
// helpers (`map`, `filter`, …), `Duplex.from` of non-streams or `fromWeb` adapters.

import { nextTick } from "internal:loop";
import {
	Duplex,
	PassThrough,
	Readable,
	ReadableState,
	Stream,
	Transform,
	Writable,
	WritableState,
	addAbortSignal,
	destroyer,
	errorOrDestroy,
	finished as eos,
	fromList,
	getDefaultHighWaterMark,
	isDestroyed,
	isDisturbed,
	isErrored,
	isIterable,
	isNodeStream,
	isReadable,
	isReadableFinished,
	isReadableNodeStream,
	isWritable,
	isWritableEnded,
	isWritableNodeStream,
	setDefaultHighWaterMark,
} from "internal:node/stream";
import { aggregateTwoErrors, errDestroyed, errNullValues, errPrematureClose } from "internal:streams";
import { Buffer } from "node:buffer";
import { AbortError, invalidArgType, invalidReturnValue, missingArgs } from "internal:errors";
import { validateObject, validateOneOf } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (err?: Dynamic) => void;

const nop = (): void => {};

// ---------------------------------------------------------------------------------------
// Async iteration (lib/internal/streams/readable.js).
// ---------------------------------------------------------------------------------------

/** Node's `streamToAsyncIterator`: wraps a legacy stream, then iterates through `'readable'`. */
function streamToAsyncIterator(stream: Dynamic, options?: Dynamic): Dynamic {
	if (typeof stream.read !== "function") stream = readableWrap(stream, { objectMode: true });
	const iter: Dynamic = createAsyncIterator(stream, options);
	iter.stream = stream;
	return iter;
}

/** Node's `createAsyncIterator`. */
async function* createAsyncIterator(stream: Dynamic, options?: Dynamic): AsyncGenerator<Dynamic> {
	let callback: () => void = nop;
	function next(this: Dynamic, resolve?: () => void): void {
		if (this === stream) {
			callback();
			callback = nop;
		} else if (resolve) {
			callback = resolve;
		}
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
			else await new Promise<void>((resolve) => next(resolve));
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

Readable.prototype[Symbol.asyncIterator] = function (this: Dynamic): Dynamic {
	return streamToAsyncIterator(this);
};

Readable.prototype.iterator = function (this: Dynamic, options?: Dynamic): Dynamic {
	if (options !== undefined) validateObject(options, "options");
	return streamToAsyncIterator(this, options);
};

Readable.prototype[Symbol.asyncDispose] = async function (this: Dynamic): Promise<void> {
	let error: Dynamic;
	if (!this.destroyed) {
		error = this.readableEnded ? null : new AbortError();
		this.destroy(error);
	}
	await new Promise((resolve, reject) => eos(this, (err: Dynamic) => (err && err !== error ? reject(err) : resolve(null))));
};

Writable.prototype[Symbol.asyncDispose] = async function (this: Dynamic): Promise<void> {
	let error: Dynamic;
	if (!this.destroyed) {
		error = this.writableFinished ? null : new AbortError();
		this.destroy(error);
	}
	await new Promise((resolve, reject) => eos(this, (err: Dynamic) => (err && err.name !== "AbortError" ? reject(err) : resolve(null))));
};
Duplex.prototype[Symbol.asyncDispose] = Readable.prototype[Symbol.asyncDispose];

/** `Readable.prototype.wrap(stream)`: a Readable over an old-style stream. */
Readable.prototype.wrap = function wrap(this: Dynamic, stream: Dynamic): Dynamic {
	let paused = false;
	stream.on("data", (chunk: Dynamic) => {
		if (!this.push(chunk) && stream.pause) {
			paused = true;
			stream.pause();
		}
	});
	stream.on("end", () => {
		this.push(null);
	});
	stream.on("error", (err: Dynamic) => {
		errorOrDestroy(this, err);
	});
	stream.on("close", () => {
		this.destroy();
	});
	stream.on("destroy", () => {
		this.destroy();
	});
	this._read = () => {
		if (paused && stream.resume) {
			paused = false;
			stream.resume();
		}
	};
	const streamKeys = Object.keys(stream);
	for (let j = 1; j < streamKeys.length; j++) {
		const i = streamKeys[j];
		if (this[i] === undefined && typeof stream[i] === "function") this[i] = stream[i].bind(stream);
	}
	return this;
};

/** `Readable.wrap(src, options)`. */
function readableWrap(src: Dynamic, options?: Dynamic): Dynamic {
	return new Readable({
		objectMode: src.readableObjectMode ?? src.objectMode ?? true,
		...options,
		destroy(err: Dynamic, callback: Callback) {
			destroyer(src, err);
			callback(err);
		},
	}).wrap(src);
}

// ---------------------------------------------------------------------------------------
// Readable.from (lib/internal/streams/from.js).
// ---------------------------------------------------------------------------------------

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
// pipeline (lib/internal/streams/pipeline.js).
// ---------------------------------------------------------------------------------------

function once(callback: Dynamic): Dynamic {
	let called = false;
	return function (this: Dynamic, ...args: Dynamic[]) {
		if (called) return;
		called = true;
		return callback.apply(this, args);
	};
}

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

Readable.from = readableFrom;
Readable.wrap = readableWrap;
Readable.toWeb = readableToWeb;
Readable._fromList = fromList;
Writable.toWeb = writableToWeb;
Duplex.toWeb = duplexToWeb;
Object.defineProperty(eos, Symbol.for("nodejs.util.promisify.custom"), {
	enumerable: true,
	get() {
		return promises.finished;
	},
});

// The class doubles as the module object of CommonJS `require("stream")`, as Node's
// `module.exports = Stream` makes it.
const exported: Dynamic = Stream;
Object.assign(exported, {
	isDestroyed,
	isDisturbed,
	isErrored,
	isReadable,
	isWritable,
	Readable,
	Writable,
	Duplex,
	Transform,
	PassThrough,
	pipeline,
	addAbortSignal,
	finished: eos,
	destroy: destroyStream,
	setDefaultHighWaterMark,
	getDefaultHighWaterMark,
	promises,
	Stream,
	_isArrayBufferView: ArrayBuffer.isView,
	_isUint8Array: (value: unknown) => value instanceof Uint8Array,
	_uint8ArrayToBuffer: (chunk: Uint8Array) => Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength),
});

export {
	Duplex,
	PassThrough,
	Readable,
	ReadableState,
	Stream,
	Transform,
	Writable,
	WritableState,
	addAbortSignal,
	destroyer,
	eos as finished,
	errorOrDestroy,
	getDefaultHighWaterMark,
	isDestroyed,
	isDisturbed,
	isErrored,
	isNodeStream,
	isReadable,
	isReadableNodeStream,
	isWritable,
	isWritableNodeStream,
	setDefaultHighWaterMark,
	destroyStream as destroy,
};
export { errPrematureClose };
export default exported;
