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
// WHATWG streams make: async iteration, the iterator helpers (`map`, `filter`, …),
// `Readable.from`, `Readable.wrap`, `Duplex.from`, `pipeline`, `compose`, `duplexPair`,
// `stream/promises`, `Symbol.asyncDispose` and the web adapters (`toWeb`, `fromWeb`).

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
	addAbortSignalNoValidate,
	destroyer,
	errorOrDestroy,
	finished as eos,
	fromList,
	getDefaultHighWaterMark,
	isDestroyed,
	isDisturbed,
	isDuplexNodeStream,
	isErrored,
	isIterable,
	isNodeStream,
	isReadable,
	isReadableFinished,
	isReadableNodeStream,
	isReadableStream,
	isTransformStream,
	isWebStream,
	isWritable,
	isWritableEnded,
	isWritableNodeStream,
	isWritableStream,
	setDefaultHighWaterMark,
} from "internal:node/stream";
import { aggregateTwoErrors, errDestroyed, errNullValues, errPrematureClose } from "internal:streams";
import { Buffer } from "node:buffer";
import { addAbortListener } from "node:events";
import { isBlob } from "internal:blob";
import { AbortError, codedError, invalidArgType, invalidArgValue, invalidReturnValue, missingArgs, outOfRange } from "internal:errors";
import { validateAbortSignal, validateBoolean, validateFunction, validateInteger, validateObject, validateOneOf } from "internal:validators";
import { ObjectAssign, ObjectDefineProperty, SafeSetOf, SymbolFor } from "internal:primordials";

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

// ---------------------------------------------------------------------------------------
// Iterator helpers (lib/internal/streams/operators.js).
// ---------------------------------------------------------------------------------------

const kEmpty = Symbol("kEmpty");
const kEof = Symbol("kEof");

/** `map(fn, options)`: an async generator of `fn`'s results, `concurrency` of them pending at once. */
function map(this: Dynamic, fn: Dynamic, options?: Dynamic): AsyncGenerator<Dynamic> {
	validateFunction(fn, "fn");
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	let concurrency = 1;
	if (options?.concurrency != null) concurrency = Math.floor(options.concurrency);
	let highWaterMark = concurrency - 1;
	if (options?.highWaterMark != null) highWaterMark = Math.floor(options.highWaterMark);
	validateInteger(concurrency, "options.concurrency", 1);
	validateInteger(highWaterMark, "options.highWaterMark", 0);
	highWaterMark += concurrency;
	return async function* map(this: Dynamic): AsyncGenerator<Dynamic> {
		const signal = AbortSignal.any([options?.signal].filter(Boolean));
		const stream = this;
		const queue: Dynamic[] = [];
		const signalOpt = { signal };
		let next: (() => void) | null = null;
		let resume: (() => void) | null = null;
		let done = false;
		let cnt = 0;
		function onCatch(): void {
			done = true;
			afterItemProcessed();
		}
		function afterItemProcessed(): void {
			cnt -= 1;
			maybeResume();
		}
		function maybeResume(): void {
			if (resume && !done && cnt < concurrency && queue.length < highWaterMark) {
				resume();
				resume = null;
			}
		}
		async function pump(): Promise<void> {
			try {
				for await (let val of stream) {
					if (done) return;
					if (signal.aborted) throw new AbortError();
					try {
						val = fn(val, signalOpt);
						if (val === kEmpty) continue;
						val = Promise.resolve(val);
					} catch (err) {
						val = Promise.reject(err);
					}
					cnt += 1;
					val.then(afterItemProcessed, onCatch);
					queue.push(val);
					if (next) {
						next();
						next = null;
					}
					if (!done && (queue.length >= highWaterMark || cnt >= concurrency)) {
						const { promise, resolve } = Promise.withResolvers<void>();
						resume = resolve;
						await promise;
					}
				}
				queue.push(kEof);
			} catch (err) {
				const val = Promise.reject(err);
				val.then(afterItemProcessed, onCatch);
				queue.push(val);
			} finally {
				done = true;
				if (next) {
					next();
					next = null;
				}
			}
		}
		pump();
		try {
			while (true) {
				while (queue.length > 0) {
					const val = await queue[0];
					if (val === kEof) return;
					if (signal.aborted) throw new AbortError();
					if (val !== kEmpty) yield val;
					queue.shift();
					maybeResume();
				}
				const { promise, resolve } = Promise.withResolvers<void>();
				next = resolve;
				await promise;
			}
		} finally {
			done = true;
			if (resume) {
				resume();
				resume = null;
			}
		}
	}.call(this);
}

/** `some(fn, options)`: whether `fn` holds for a chunk. */
async function some(this: Dynamic, fn: Dynamic, options: Dynamic = undefined): Promise<boolean> {
	for await (const _ of filter.call(this, fn, options)) return true;
	return false;
}

/** `every(fn, options)`: whether `fn` holds for every chunk. */
async function every(this: Dynamic, fn: Dynamic, options: Dynamic = undefined): Promise<boolean> {
	validateFunction(fn, "fn");
	return !(await some.call(this, async (...args: Dynamic[]) => !(await fn(...args)), options));
}

/** `find(fn, options)`: the first chunk `fn` holds for. */
async function find(this: Dynamic, fn: Dynamic, options?: Dynamic): Promise<Dynamic> {
	for await (const result of filter.call(this, fn, options)) return result;
	return undefined;
}

/** `forEach(fn, options)`: runs `fn` on every chunk. */
async function forEach(this: Dynamic, fn: Dynamic, options?: Dynamic): Promise<void> {
	validateFunction(fn, "fn");
	async function forEachFn(value: Dynamic, options: Dynamic): Promise<symbol> {
		await fn(value, options);
		return kEmpty;
	}
	for await (const _ of map.call(this, forEachFn, options));
}

/** `filter(fn, options)`: the chunks `fn` holds for. */
function filter(this: Dynamic, fn: Dynamic, options?: Dynamic): AsyncGenerator<Dynamic> {
	validateFunction(fn, "fn");
	async function filterFn(value: Dynamic, options: Dynamic): Promise<Dynamic> {
		if (await fn(value, options)) return value;
		return kEmpty;
	}
	return map.call(this, filterFn, options);
}

/** `reduce(reducer, initialValue, options)`. */
async function reduce(this: Dynamic, reducer: Dynamic, initialValue: Dynamic, options: Dynamic): Promise<Dynamic> {
	validateFunction(reducer, "reducer");
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	// biome-ignore lint/complexity/noArguments: an explicit `undefined` initial value counts
	let hasInitialValue = arguments.length > 1;
	if (options?.signal?.aborted) {
		const err = new AbortError(undefined, { cause: options.signal.reason });
		this.once("error", nop);
		await finishedPromise(this.destroy(err));
		throw err;
	}
	const ac = new AbortController();
	const signal = ac.signal;
	if (options?.signal) options.signal.addEventListener("abort", () => ac.abort(), { once: true });
	let gotAnyItemFromStream = false;
	try {
		for await (const value of this) {
			gotAnyItemFromStream = true;
			if (options?.signal?.aborted) throw new AbortError();
			if (!hasInitialValue) {
				initialValue = value;
				hasInitialValue = true;
			} else {
				initialValue = await reducer(initialValue, value, { signal });
			}
		}
		if (!gotAnyItemFromStream && !hasInitialValue) {
			const err: Dynamic = missingArgs("reduce");
			err.message = "Reduce of an empty stream requires an initial value";
			throw err;
		}
	} finally {
		ac.abort();
	}
	return initialValue;
}

/** `toArray(options)`: every chunk. */
async function toArray(this: Dynamic, options?: Dynamic): Promise<Dynamic[]> {
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	const result: Dynamic[] = [];
	for await (const val of this) {
		if (options?.signal?.aborted) throw new AbortError(undefined, { cause: options.signal.reason });
		result.push(val);
	}
	return result;
}

/** `flatMap(fn, options)`: the chunks of the iterables `fn` returns. */
function flatMap(this: Dynamic, fn: Dynamic, options?: Dynamic): AsyncGenerator<Dynamic> {
	const values = map.call(this, fn, options);
	return async function* flatMap(this: Dynamic): AsyncGenerator<Dynamic> {
		for await (const val of values) yield* val;
	}.call(this);
}

/** `Number(number)`, `NaN` as 0, negative numbers refused. */
function toIntegerOrInfinity(number: Dynamic): number {
	number = Number(number);
	if (Number.isNaN(number)) return 0;
	if (number < 0) throw outOfRange("number", ">= 0", number);
	return number;
}

/** `drop(number, options)`: the chunks after the first `number`. */
function drop(this: Dynamic, number: Dynamic, options: Dynamic = undefined): AsyncGenerator<Dynamic> {
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	number = toIntegerOrInfinity(number);
	return async function* drop(this: Dynamic): AsyncGenerator<Dynamic> {
		if (options?.signal?.aborted) throw new AbortError();
		for await (const val of this) {
			if (options?.signal?.aborted) throw new AbortError();
			if (number-- <= 0) yield val;
		}
	}.call(this);
}

/** `take(number, options)`: the first `number` chunks. */
function take(this: Dynamic, number: Dynamic, options: Dynamic = undefined): AsyncGenerator<Dynamic> {
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	number = toIntegerOrInfinity(number);
	return async function* take(this: Dynamic): AsyncGenerator<Dynamic> {
		if (options?.signal?.aborted) throw new AbortError();
		for await (const val of this) {
			if (options?.signal?.aborted) throw new AbortError();
			if (number-- > 0) yield val;
			if (number <= 0) return;
		}
	}.call(this);
}

/** Defines the operator `op` as the non-enumerable `Readable.prototype[key]`, refusing `new`. */
function defineOperator(key: string, op: Dynamic, returnsStream: boolean): void {
	function fn(this: Dynamic, ...args: Dynamic[]): Dynamic {
		if (new.target) throw codedError("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor", TypeError);
		const result = Reflect.apply(op, this, args);
		return returnsStream ? Readable.from(result) : result;
	}
	ObjectDefineProperty(fn, "name", { value: op.name });
	ObjectDefineProperty(fn, "length", { value: op.length });
	ObjectDefineProperty(Readable.prototype, key, { value: fn, enumerable: false, configurable: true, writable: true });
}

const streamReturningOperators: Dynamic = { drop, filter, flatMap, map, take };
for (const key in streamReturningOperators) defineOperator(key, streamReturningOperators[key], true);
const promiseReturningOperators: Dynamic = { every, forEach, reduce, toArray, some, find };
for (const key in promiseReturningOperators) defineOperator(key, promiseReturningOperators[key], false);

// ---------------------------------------------------------------------------------------
// duplexPair (lib/internal/streams/duplexpair.js).
// ---------------------------------------------------------------------------------------

const kCallback = Symbol("Callback");
const kInitOtherSide = Symbol("InitOtherSide");

/** One side of a `duplexPair`: what it writes, the other side reads. */
class DuplexSide extends Duplex {
	#otherSide: Dynamic = null;
	[kCallback]: (() => void) | null = null;

	[kInitOtherSide](otherSide: Dynamic): void {
		this.#otherSide = otherSide;
	}

	_read(): void {
		const callback = this[kCallback];
		if (callback) {
			this[kCallback] = null;
			callback();
		}
	}

	_write(chunk: Dynamic, _encoding: string, callback: () => void): void {
		if (chunk.length === 0) {
			nextTick(callback);
		} else {
			this.#otherSide.push(chunk);
			this.#otherSide[kCallback] = callback;
		}
	}

	_final(callback: () => void): void {
		this.#otherSide.on("end", callback);
		this.#otherSide.push(null);
	}

	_destroy(err: Dynamic, callback: Callback): void {
		const otherSide = this.#otherSide;
		if (otherSide !== null && !otherSide.destroyed) otherSide.destroy();
		callback(err);
	}
}

/** `duplexPair(options)`: two `Duplex` streams connected to each other. */
function duplexPair(options?: Dynamic): [Dynamic, Dynamic] {
	const side0 = new DuplexSide(options);
	const side1 = new DuplexSide(options);
	side0[kInitOtherSide](side1);
	side1[kInitOtherSide](side0);
	return [side0, side1];
}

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

/** Node's `from(Readable, iterable, opts)`: a stream of class `Class` reading `iterable`. */
function streamFrom(Class: Dynamic, iterable: Dynamic, opts?: Dynamic): Dynamic {
	if (typeof iterable === "string" || iterable instanceof Buffer) {
		return new Class({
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
	const readable = new Class({ objectMode: true, highWaterMark: 1, ...opts });
	const originalDestroy = readable._destroy;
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
	readable._destroy = function (this: Dynamic, error: Dynamic, cb: Callback): void {
		originalDestroy.call(this, error, (destroyError: Dynamic) => {
			const combinedError = destroyError || error;
			close(combinedError).then(
				() => nextTick(cb, combinedError),
				(closeError: Dynamic) => nextTick(cb, aggregateTwoErrors(combinedError, closeError)),
			);
		});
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

/** `stream/promises`' `finished(stream, opts)`; `opts.cleanup` removes the listeners once settled. */
function finishedPromise(stream: Dynamic, opts?: Dynamic): Promise<void> {
	let autoCleanup = false;
	if (opts === null) opts = {};
	if (opts?.cleanup) {
		validateBoolean(opts.cleanup, "cleanup");
		autoCleanup = opts.cleanup;
	}
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	try {
		const cleanup = eos(stream, opts, (err: Dynamic) => {
			if (autoCleanup) cleanup();
			if (err) reject(err);
			else resolve();
		});
	} catch (err) {
		reject(err);
	}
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
	// Legacy streams are not iterable.
	if (isReadableNodeStream(val)) return fromReadable(val);
	throw invalidArgType("val", ["Readable", "Iterable", "AsyncIterable"], val);
}

/** Iterates a readable node stream, wrapping it only once iteration starts. */
async function* fromReadable(val: Dynamic): AsyncGenerator<Dynamic> {
	yield* Readable.prototype[Symbol.asyncIterator].call(val);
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

/** Writes `readable`'s chunks to a WHATWG `writable` (or a transform stream's writable side). */
async function pumpToWeb(readable: Dynamic, writable: Dynamic, finish: Callback, end: boolean): Promise<void> {
	if (isTransformStream(writable)) writable = writable.writable;
	const writer = writable.getWriter();
	try {
		for await (const chunk of readable) {
			await writer.ready;
			writer.write(chunk).catch(nop);
		}
		await writer.ready;
		if (end) await writer.close();
		finish();
	} catch (err) {
		try {
			await writer.abort(err);
			finish(err);
		} catch (abortError) {
			finish(abortError);
		}
	}
}

function pipeStreams(src: Dynamic, dst: Dynamic, finish: Callback, finishOnlyHandleError: Callback, end: boolean): () => void {
	let ended = false;
	dst.on("close", () => {
		// The destination closed before the source completed.
		if (!ended) finishOnlyHandleError(errPrematureClose());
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
		finish();
	}
	eos(src, { readable: true, writable: false }, (err: Dynamic) => {
		const rState = src._readableState;
		if (err && err.code === "ERR_STREAM_PREMATURE_CLOSE" && rState?.ended && !rState.errored && !rState.errorEmitted) {
			// A readable that emits 'close' before 'end' still ends.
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
	const ac = new AbortController();
	const signal = ac.signal;
	const outerSignal = opts?.signal;
	// The listeners of a readable last stream go once the pipeline succeeds.
	const lastStreamCleanup: (() => void)[] = [];
	validateAbortSignal(outerSignal, "options.signal");
	function abort(): void {
		finishImpl(new AbortError(undefined, { cause: outerSignal?.reason }), false);
	}
	let disposable: Dynamic;
	if (outerSignal) disposable = addAbortListener(outerSignal, abort);
	let error: Dynamic;
	let value: Dynamic;
	const destroys: ((err: Dynamic) => void)[] = [];
	let finishCount = 0;
	function finish(err?: Dynamic): void {
		finishImpl(err, --finishCount === 0);
	}
	function finishOnlyHandleError(err?: Dynamic): void {
		finishImpl(err, false);
	}
	function finishImpl(err: Dynamic, final: boolean): void {
		if (err && (!error || error.code === "ERR_STREAM_PREMATURE_CLOSE" || error.name === "AbortError")) error = err;
		if (!error && !final) return;
		while (destroys.length) (destroys.shift() as (err: Dynamic) => void)(error);
		disposable?.[Symbol.dispose]();
		ac.abort();
		if (final) {
			if (!error) for (const cleanup of lastStreamCleanup) cleanup();
			nextTick(callback, error, value);
		}
	}
	let ret: Dynamic;
	for (let i = 0; i < streams.length; i++) {
		const stream = streams[i];
		const reading = i < streams.length - 1;
		const writing = i > 0;
		const next = i + 1 < streams.length ? streams[i + 1] : null;
		const end = reading || opts?.end !== false;
		const isLastStream = i === streams.length - 1;
		if (isNodeStream(stream)) {
			if (next !== null && (next?.closed || next?.destroyed)) {
				throw codedError("ERR_STREAM_UNABLE_TO_PIPE", "Cannot pipe to a closed or destroyed stream");
			}
			if (end) {
				const { destroy, cleanup } = pipelineDestroyer(stream, reading, writing);
				destroys.push(destroy);
				if (isReadable(stream) && isLastStream) lastStreamCleanup.push(cleanup);
			}
			// Catches the errors after the pipe or pump completed.
			const onError = (err: Dynamic) => {
				if (err && err.name !== "AbortError" && err.code !== "ERR_STREAM_PREMATURE_CLOSE") finishOnlyHandleError(err);
			};
			stream.on("error", onError);
			if (isReadable(stream) && isLastStream) lastStreamCleanup.push(() => stream.removeListener("error", onError));
		}
		if (i === 0) {
			if (typeof stream === "function") {
				ret = stream({ signal });
				if (!isIterable(ret)) throw invalidReturnValue("Iterable, AsyncIterable or Stream", "source", ret);
			} else if (isIterable(stream) || isReadableNodeStream(stream) || isTransformStream(stream)) {
				ret = stream;
			} else {
				ret = duplexify(stream, "body");
			}
		} else if (typeof stream === "function") {
			ret = makeAsyncIterable(isTransformStream(ret) ? ret?.readable : ret);
			ret = stream(ret, { signal });
			if (reading) {
				if (!isIterable(ret, true)) throw invalidReturnValue("AsyncIterable", `transform[${i - 1}]`, ret);
			} else {
				// A last argument that is not a stream gets a proxy stream, so the pipeline always
				// returns a stream.
				const pt = new PassThrough({ objectMode: true });
				// Promises/A+: `then` may be a getter that throws when read twice.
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
				} else if (isReadableStream(ret) || isTransformStream(ret)) {
					finishCount++;
					pumpToNode(ret.readable || ret, pt, finish, end);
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
				const cleanup = pipeStreams(ret, stream, finish, finishOnlyHandleError, end);
				if (isReadable(stream) && isLastStream) lastStreamCleanup.push(cleanup);
			} else if (isTransformStream(ret) || isReadableStream(ret)) {
				finishCount++;
				pumpToNode(ret.readable || ret, stream, finish, end);
			} else if (isIterable(ret)) {
				finishCount++;
				pumpToNode(ret, stream, finish, end);
			} else {
				throw invalidArgType("val", ["Readable", "Iterable", "AsyncIterable", "ReadableStream", "TransformStream"], ret);
			}
			ret = stream;
		} else if (isWebStream(stream)) {
			if (isReadableNodeStream(ret)) {
				finishCount++;
				pumpToWeb(makeAsyncIterable(ret), stream, finish, end);
			} else if (isReadableStream(ret) || isIterable(ret)) {
				finishCount++;
				pumpToWeb(ret, stream, finish, end);
			} else if (isTransformStream(ret)) {
				finishCount++;
				pumpToWeb(ret.readable, stream, finish, end);
			} else {
				throw invalidArgType("val", ["Readable", "Iterable", "AsyncIterable", "ReadableStream", "TransformStream"], ret);
			}
			ret = stream;
		} else {
			ret = duplexify(stream, "body");
		}
	}
	if (signal?.aborted || outerSignal?.aborted) nextTick(abort);
	return ret;
}

/** `pipeline(...streams, callback)`: pipes the streams together and calls back once all finished or one failed. */
export function pipeline(...streams: Dynamic[]): Dynamic {
	validateFunction(streams[streams.length - 1], "streams[stream.length - 1]");
	return pipelineImpl(streams, once(streams.pop()));
}

function pipelinePromise(...streams: Dynamic[]): Promise<Dynamic> {
	const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
	let signal: Dynamic;
	let end: Dynamic;
	const last = streams[streams.length - 1];
	if (last && typeof last === "object" && !isNodeStream(last) && !isIterable(last) && !isWebStream(last)) {
		const options = streams.pop();
		signal = options.signal;
		end = options.end;
	}
	try {
		pipelineImpl(
			streams,
			(err: Dynamic, value: Dynamic) => {
				if (err) reject(err);
				else resolve(value);
			},
			{ signal, end },
		);
	} catch (err) {
		reject(err);
	}
	return promise;
}

// ── Web stream adapters (lib/internal/webstreams/adapters.js) ─────────────────────────────

/** zlib result codes that are failures: Node's negative codes and `Z_NEED_DICT`. */
const ZLIB_FAILURES = SafeSetOf(["Z_NEED_DICT", "Z_ERRNO", "Z_STREAM_ERROR", "Z_DATA_ERROR", "Z_MEM_ERROR", "Z_BUF_ERROR", "Z_VERSION_ERROR"]);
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

/** Whether `Duplex.toWeb` warned about `options.type` (DEP0201) already. */
let duplexToWebTypeWarned = false;

/**
 * `Duplex.toWeb(duplex[, { readableType }])`: `{ readable, writable }` over the duplex's two
 * sides ([`readableToWeb`], [`writableToWeb`]); a side the duplex lacks is already closed.
 */
function duplexToWeb(duplex: Dynamic, options: Dynamic = {}): Dynamic {
	if (typeof duplex?._writableState !== "object" || typeof duplex?._readableState !== "object") {
		throw invalidArgType("duplex", "stream.Duplex", duplex);
	}
	validateObject(options, "options");
	if (options.type !== undefined && !duplexToWebTypeWarned) {
		duplexToWebTypeWarned = true;
		process.emitWarning(
			"Passing 'options.type' to Duplex.toWeb() is deprecated. Use 'options.readableType' instead.",
			"DeprecationWarning",
			"DEP0201",
		);
	}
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

/** Calls a Node callback from a promise reaction; a throw escapes to the next tick as an uncaught exception. */
function callbackOutsidePromise(callback: Callback, error?: Dynamic): void {
	try {
		callback(error);
	} catch (err) {
		nextTick(() => {
			throw err;
		});
	}
}

/** A string chunk as bytes in `encoding`, for a WHATWG writer. */
function encodeChunk(chunk: Dynamic, encoding: Dynamic): Dynamic {
	const bytes = Buffer.from(chunk, encoding);
	return new Uint8Array(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

/** The `writev`, `write` and `final` of a Node stream over the WHATWG `writer`. */
function writerMethods(stream: () => Dynamic, writer: Dynamic, decodeStrings: boolean, objectMode: boolean, isClosed: () => boolean): Dynamic {
	return {
		writev(chunks: Dynamic[], callback: Callback) {
			const done = (error: Dynamic) => {
				error = error.filter((e: Dynamic) => e);
				try {
					callback(error.length === 0 ? undefined : error);
				} catch (err) {
					nextTick(() => destroyer(stream(), err));
				}
			};
			writer.ready.then(() => Promise.all(chunks.map((data) => writer.write(data.chunk))).then(done, done), done);
		},
		write(chunk: Dynamic, encoding: Dynamic, callback: Callback) {
			if (typeof chunk === "string" && decodeStrings && !objectMode) chunk = encodeChunk(chunk, encoding);
			const done = (error?: Dynamic) => {
				try {
					callback(error);
				} catch (err) {
					destroyer(stream(), err);
				}
			};
			writer.ready.then(() => writer.write(chunk).then(done, done), done);
		},
		final(callback: Callback) {
			const done = (error?: Dynamic) => {
				try {
					callback(error);
				} catch (err) {
					nextTick(() => destroyer(stream(), err));
				}
			};
			if (!isClosed()) writer.close().then(done, done);
		},
	};
}

/** `Readable.fromWeb(readableStream[, options])`: a `Readable` reading the stream through a reader. */
function readableFromWeb(readableStream: Dynamic, options: Dynamic = {}): Dynamic {
	if (!(readableStream instanceof ReadableStream)) throw invalidArgType("readableStream", "ReadableStream", readableStream);
	validateObject(options, "options");
	const { highWaterMark, encoding, objectMode = false, signal } = options;
	if (encoding !== undefined && !Buffer.isEncoding(encoding)) throw invalidArgValue(encoding, "options.encoding");
	validateBoolean(objectMode, "options.objectMode");
	const reader = readableStream.getReader();
	let closed = false;
	const readable: Dynamic = new Readable({
		objectMode,
		highWaterMark,
		encoding,
		signal,
		read() {
			reader.read().then(
				(chunk: Dynamic) => {
					if (chunk.done) readable.push(null);
					else readable.push(chunk.value);
				},
				(error: Dynamic) => destroyer(readable, error),
			);
		},
		destroy(error: Dynamic, callback: Callback) {
			const done = () => callbackOutsidePromise(callback, error);
			if (!closed) {
				reader.cancel(error).then(done, done);
				return;
			}
			done();
		},
	});
	reader.closed.then(
		() => {
			closed = true;
		},
		(error: Dynamic) => {
			closed = true;
			destroyer(readable, error);
		},
	);
	return readable;
}

/** `Writable.fromWeb(writableStream[, options])`: a `Writable` writing to the stream through a writer. */
function writableFromWeb(writableStream: Dynamic, options: Dynamic = {}): Dynamic {
	if (!(writableStream instanceof WritableStream)) throw invalidArgType("writableStream", "WritableStream", writableStream);
	validateObject(options, "options");
	const { highWaterMark, decodeStrings = true, objectMode = false, signal } = options;
	validateBoolean(objectMode, "options.objectMode");
	validateBoolean(decodeStrings, "options.decodeStrings");
	const writer = writableStream.getWriter();
	let closed = false;
	const writable: Dynamic = new Writable({
		highWaterMark,
		objectMode,
		decodeStrings,
		signal,
		...writerMethods(() => writable, writer, decodeStrings, objectMode, () => closed),
		destroy(error: Dynamic, callback: Callback) {
			const done = () => callbackOutsidePromise(callback, error);
			if (!closed) {
				(error != null ? writer.abort(error) : writer.close()).then(done, done);
				return;
			}
			done();
		},
	});
	writer.closed.then(
		() => {
			closed = true;
			if (!isWritableEnded(writable)) destroyer(writable, errPrematureClose());
		},
		(error: Dynamic) => {
			closed = true;
			destroyer(writable, error);
		},
	);
	return writable;
}

/** `Duplex.fromWeb({ readable, writable }[, options])`: a `Duplex` over a WHATWG stream pair. */
function duplexFromWeb(pair: Dynamic = {}, options: Dynamic = {}): Dynamic {
	validateObject(pair, "pair");
	const { readable: readableStream, writable: writableStream } = pair;
	if (!(readableStream instanceof ReadableStream)) throw invalidArgType("pair.readable", "ReadableStream", readableStream);
	if (!(writableStream instanceof WritableStream)) throw invalidArgType("pair.writable", "WritableStream", writableStream);
	validateObject(options, "options");
	const { allowHalfOpen = false, objectMode = false, encoding, decodeStrings = true, highWaterMark, signal } = options;
	validateBoolean(objectMode, "options.objectMode");
	if (encoding !== undefined && !Buffer.isEncoding(encoding)) throw invalidArgValue(encoding, "options.encoding");
	const writer = writableStream.getWriter();
	const reader = readableStream.getReader();
	let writableClosed = false;
	let readableClosed = false;
	const duplex: Dynamic = new Duplex({
		allowHalfOpen,
		highWaterMark,
		objectMode,
		encoding,
		decodeStrings,
		signal,
		...writerMethods(() => duplex, writer, decodeStrings, objectMode, () => writableClosed),
		read() {
			reader.read().then(
				(chunk: Dynamic) => {
					if (chunk.done) duplex.push(null);
					else duplex.push(chunk.value);
				},
				(error: Dynamic) => destroyer(duplex, error),
			);
		},
		destroy(error: Dynamic, callback: Callback) {
			const done = () => callbackOutsidePromise(callback, error);
			async function closeWriter(): Promise<void> {
				if (!writableClosed) await writer.abort(error);
			}
			async function closeReader(): Promise<void> {
				if (!readableClosed) await reader.cancel(error);
			}
			if (!writableClosed || !readableClosed) {
				Promise.all([closeWriter(), closeReader()]).then(done, done);
				return;
			}
			done();
		},
	});
	writer.closed.then(
		() => {
			writableClosed = true;
			if (!isWritableEnded(duplex)) destroyer(duplex, errPrematureClose());
		},
		(error: Dynamic) => {
			writableClosed = true;
			readableClosed = true;
			destroyer(duplex, error);
		},
	);
	reader.closed.then(
		() => {
			readableClosed = true;
		},
		(error: Dynamic) => {
			writableClosed = true;
			readableClosed = true;
			destroyer(duplex, error);
		},
	);
	return duplex;
}

// ---------------------------------------------------------------------------------------
// Duplex.from (lib/internal/streams/duplexify.js).
// ---------------------------------------------------------------------------------------

/** The `Duplex` `Duplex.from` makes, which can start with a side already finished. */
class Duplexify extends Duplex {
	constructor(options?: Dynamic) {
		super(options);
		if (options?.readable === false) {
			this._readableState.readable = false;
			this._readableState.ended = true;
			this._readableState.endEmitted = true;
		}
		if (options?.writable === false) {
			this._writableState.writable = false;
			this._writableState.ending = true;
			this._writableState.ended = true;
			this._writableState.finished = true;
		}
	}
}

/** Node's `duplexify(body, name)`: `body` (a stream, web stream, iterable, function, promise, Blob or pair) as a `Duplex`. */
function duplexify(body: Dynamic, name: string): Dynamic {
	if (isDuplexNodeStream(body)) return body;
	if (isReadableNodeStream(body)) return duplexifyPair({ readable: body });
	if (isWritableNodeStream(body)) return duplexifyPair({ writable: body });
	if (isNodeStream(body)) return duplexifyPair({ writable: false, readable: false });
	if (isReadableStream(body)) return duplexifyPair({ readable: readableFromWeb(body) });
	if (isWritableStream(body)) return duplexifyPair({ writable: writableFromWeb(body) });
	if (typeof body === "function") {
		const { value, write, final, destroy } = fromAsyncGen(body);
		// `body` may be a constructor function rather than an async generator function.
		if (isDuplexNodeStream(value)) return value;
		if (isIterable(value)) return streamFrom(Duplexify, value, { objectMode: true, write, final, destroy });
		const then = value?.then;
		if (typeof then === "function") {
			let d: Dynamic;
			const promise = then.call(
				value,
				(val: Dynamic) => {
					if (val != null) throw invalidReturnValue("nully", "body", val);
				},
				(err: Dynamic) => {
					destroyer(d, err);
				},
			);
			d = new Duplexify({
				objectMode: true,
				readable: false,
				write,
				final(cb: Callback) {
					final(async () => {
						try {
							await promise;
							nextTick(cb, null);
						} catch (err) {
							nextTick(cb, err);
						}
					});
				},
				destroy,
			});
			return d;
		}
		throw invalidReturnValue("Iterable, AsyncIterable or AsyncFunction", name, value);
	}
	if (isBlob(body)) return duplexify(body.arrayBuffer(), name);
	if (isIterable(body)) return streamFrom(Duplexify, body, { objectMode: true, writable: false });
	if (isReadableStream(body?.readable) && isWritableStream(body?.writable)) return duplexFromWeb(body);
	if (typeof body?.writable === "object" || typeof body?.readable === "object") {
		const readable = body?.readable ? (isReadableNodeStream(body?.readable) ? body?.readable : duplexify(body.readable, name)) : undefined;
		const writable = body?.writable ? (isWritableNodeStream(body?.writable) ? body?.writable : duplexify(body.writable, name)) : undefined;
		return duplexifyPair({ readable, writable });
	}
	const then = body?.then;
	if (typeof then === "function") {
		let d: Dynamic;
		then.call(
			body,
			(val: Dynamic) => {
				if (val != null) d.push(val);
				d.push(null);
			},
			(err: Dynamic) => {
				destroyer(d, err);
			},
		);
		d = new Duplexify({ objectMode: true, writable: false, read() {} });
		return d;
	}
	throw invalidArgType(
		name,
		["Blob", "ReadableStream", "WritableStream", "Stream", "Iterable", "AsyncIterable", "Function", "{ readable, writable } pair", "Promise"],
		body,
	);
}

/** Node's `fromAsyncGen(fn)`: runs `fn` on an async generator of the written chunks, with the writable side's methods. */
function fromAsyncGen(fn: Dynamic): Dynamic {
	let { promise, resolve } = Promise.withResolvers<Dynamic>() as { promise: Dynamic; resolve: Dynamic };
	const ac = new AbortController();
	const signal = ac.signal;
	const value = fn(
		(async function* () {
			while (true) {
				const current = promise;
				promise = null;
				const { chunk, done, cb } = await current;
				nextTick(cb);
				if (done) return;
				if (signal.aborted) throw new AbortError(undefined, { cause: signal.reason });
				({ promise, resolve } = Promise.withResolvers<Dynamic>());
				yield chunk;
			}
		})(),
		{ signal },
	);
	return {
		value,
		write(chunk: Dynamic, _encoding: Dynamic, cb: Callback) {
			const current = resolve;
			resolve = null;
			current({ chunk, done: false, cb });
		},
		final(cb: Callback) {
			const current = resolve;
			resolve = null;
			current({ done: true, cb });
		},
		destroy(err: Dynamic, cb: Callback) {
			ac.abort(err);
			// Unblocks a source waiting for the next write, so the readable side sees the abort.
			if (resolve !== null) {
				const current = resolve;
				resolve = null;
				current({ done: true, cb() {} });
			}
			cb(err);
		},
	};
}

/** Node's `_duplexify(pair)`: a `Duplex` writing to `pair.writable` and reading `pair.readable`. */
function duplexifyPair(pair: Dynamic): Dynamic {
	const r = pair.readable && typeof pair.readable.read !== "function" ? readableWrap(pair.readable) : pair.readable;
	const w = pair.writable;
	let readable = !!isReadable(r);
	let writable = !!isWritable(w);
	let ondrain: Dynamic;
	let onfinish: Dynamic;
	let onreadable: Dynamic;
	let onclose: Dynamic;
	function onfinished(err: Dynamic): void {
		const cb = onclose;
		onclose = null;
		if (cb) cb(err);
		else if (err) d.destroy(err);
	}
	const d: Dynamic = new Duplexify({
		readableObjectMode: !!r?.readableObjectMode,
		writableObjectMode: !!w?.writableObjectMode,
		readable,
		writable,
	});
	if (writable) {
		eos(w, (err: Dynamic) => {
			writable = false;
			if (err) destroyer(r, err);
			onfinished(err);
		});
		d._write = function (chunk: Dynamic, encoding: Dynamic, callback: Callback): void {
			if (w.write(chunk, encoding)) callback();
			else ondrain = callback;
		};
		d._final = function (callback: Callback): void {
			w.end();
			onfinish = callback;
		};
		w.on("drain", () => {
			if (ondrain) {
				const cb = ondrain;
				ondrain = null;
				cb();
			}
		});
		w.on("finish", () => {
			if (onfinish) {
				const cb = onfinish;
				onfinish = null;
				cb();
			}
		});
	}
	if (readable) {
		eos(r, (err: Dynamic) => {
			readable = false;
			if (err) destroyer(w, err);
			onfinished(err);
		});
		r.on("readable", () => {
			if (onreadable) {
				const cb = onreadable;
				onreadable = null;
				cb();
			}
		});
		r.on("end", () => {
			d.push(null);
		});
		d._read = function (): void {
			while (true) {
				const buf = r.read();
				if (buf === null) {
					onreadable = d._read;
					return;
				}
				if (!d.push(buf)) return;
			}
		};
	}
	d._destroy = function (err: Dynamic, callback: Callback): void {
		if (!err && onclose !== null) err = new AbortError();
		onreadable = null;
		ondrain = null;
		onfinish = null;
		if (onclose === null) {
			callback(err);
		} else {
			onclose = callback;
			destroyer(w, err);
			destroyer(r, err);
		}
	};
	return d;
}

// ---------------------------------------------------------------------------------------
// compose (lib/internal/streams/compose.js).
// ---------------------------------------------------------------------------------------

/** `compose(...streams)`: one `Duplex` writing to the first stream and reading the last, piped together. */
function composeStreams(...streams: Dynamic[]): Dynamic {
	if (streams.length === 0) throw missingArgs("streams");
	if (streams.length === 1) return duplexify(streams[0], "body");
	const orgStreams = streams.slice();
	if (typeof streams[0] === "function") streams[0] = duplexify(streams[0], "body");
	if (typeof streams[streams.length - 1] === "function") {
		const idx = streams.length - 1;
		streams[idx] = duplexify(streams[idx], "body");
	}
	for (let n = 0; n < streams.length; ++n) {
		if (!isNodeStream(streams[n]) && !isWebStream(streams[n])) continue;
		if (n < streams.length - 1 && !(isReadable(streams[n]) || isReadableStream(streams[n]) || isTransformStream(streams[n]))) {
			throw invalidArgValue(`streams[${n}]`, orgStreams[n], "must be readable");
		}
		if (n > 0 && !(isWritable(streams[n]) || isWritableStream(streams[n]) || isTransformStream(streams[n]))) {
			throw invalidArgValue(`streams[${n}]`, orgStreams[n], "must be writable");
		}
	}
	let ondrain: Dynamic;
	let onfinish: Dynamic;
	let onreadable: Dynamic;
	let onclose: Dynamic;
	let d: Dynamic;
	function onfinished(err: Dynamic): void {
		const cb = onclose;
		onclose = null;
		if (cb) cb(err);
		else if (err) d.destroy(err);
		else if (!readable && !writable) d.destroy();
	}
	const head = streams[0];
	const tail = pipeline(streams, onfinished);
	const writable = !!(isWritable(head) || isWritableStream(head) || isTransformStream(head));
	const readable = !!(isReadable(tail) || isReadableStream(tail) || isTransformStream(tail));
	d = new Duplex({
		writableObjectMode: !!head?.writableObjectMode,
		readableObjectMode: !!tail?.readableObjectMode,
		writable,
		readable,
	});
	if (writable) {
		if (isNodeStream(head)) {
			d._write = function (chunk: Dynamic, encoding: Dynamic, callback: Callback): void {
				if (head.write(chunk, encoding)) callback();
				else ondrain = callback;
			};
			d._final = function (callback: Callback): void {
				head.end();
				onfinish = callback;
			};
			head.on("drain", () => {
				if (ondrain) {
					const cb = ondrain;
					ondrain = null;
					cb();
				}
			});
		} else if (isWebStream(head)) {
			const writer = (isTransformStream(head) ? head.writable : head).getWriter();
			d._write = async function (chunk: Dynamic, _encoding: Dynamic, callback: Callback): Promise<void> {
				try {
					await writer.ready;
					writer.write(chunk).catch(nop);
					callback();
				} catch (err) {
					callback(err);
				}
			};
			d._final = async function (callback: Callback): Promise<void> {
				try {
					await writer.ready;
					writer.close().catch(nop);
					onfinish = callback;
				} catch (err) {
					callback(err);
				}
			};
		}
		const toRead = isTransformStream(tail) ? tail.readable : tail;
		eos(toRead, () => {
			if (onfinish) {
				const cb = onfinish;
				onfinish = null;
				cb();
			}
		});
	}
	if (readable) {
		if (isNodeStream(tail)) {
			tail.on("readable", () => {
				if (onreadable) {
					const cb = onreadable;
					onreadable = null;
					cb();
				}
			});
			tail.on("end", () => {
				d.push(null);
			});
			d._read = function (): void {
				while (true) {
					const buf = tail.read();
					if (buf === null) {
						onreadable = d._read;
						return;
					}
					if (!d.push(buf)) return;
				}
			};
		} else if (isWebStream(tail)) {
			const reader = (isTransformStream(tail) ? tail.readable : tail).getReader();
			d._read = async function (): Promise<void> {
				while (true) {
					try {
						const { value, done } = await reader.read();
						if (!d.push(value)) return;
						if (done) {
							d.push(null);
							return;
						}
					} catch {
						return;
					}
				}
			};
		}
	}
	d._destroy = function (err: Dynamic, callback: Callback): void {
		if (!err && onclose !== null) err = new AbortError();
		onreadable = null;
		ondrain = null;
		onfinish = null;
		if (isNodeStream(tail)) destroyer(tail, err);
		if (onclose === null) callback(err);
		else onclose = callback;
	};
	return d;
}

/** `readable.compose(stream[, options])`: `compose(this, stream)`, aborted by `options.signal`. */
Readable.prototype.compose = function compose(this: Dynamic, stream: Dynamic, options?: Dynamic): Dynamic {
	if (options != null) validateObject(options, "options");
	if (options?.signal != null) validateAbortSignal(options.signal, "options.signal");
	const composedStream = composeStreams(this, stream);
	if (options?.signal) addAbortSignalNoValidate(options.signal, composedStream);
	return composedStream;
};

/** `stream.destroy(stream, err)`. */
function destroyStream(stream: Dynamic, err?: Dynamic): void {
	destroyer(stream, err);
}

export const promises = { pipeline: pipelinePromise, finished: finishedPromise };

Readable.from = function from(iterable: Dynamic, opts?: Dynamic): Dynamic {
	return streamFrom(Readable, iterable, opts);
};
Readable.wrap = readableWrap;
Readable.toWeb = readableToWeb;
Readable.fromWeb = readableFromWeb;
Writable.fromWeb = writableFromWeb;
Duplex.fromWeb = duplexFromWeb;
Duplex.from = function from(body: Dynamic): Dynamic {
	return duplexify(body, "body");
};
Readable._fromList = fromList;
Writable.toWeb = writableToWeb;
Duplex.toWeb = duplexToWeb;
ObjectDefineProperty(pipeline, SymbolFor("nodejs.util.promisify.custom"), {
	enumerable: true,
	get() {
		return promises.pipeline;
	},
});
ObjectDefineProperty(eos, SymbolFor("nodejs.util.promisify.custom"), {
	enumerable: true,
	get() {
		return promises.finished;
	},
});

// The class doubles as the module object of CommonJS `require("stream")`, as Node's
// `module.exports = Stream` makes it.
const exported: Dynamic = Stream;
ObjectAssign(exported, {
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
	duplexPair,
	compose: composeStreams,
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
	duplexPair,
	composeStreams as compose,
};
export { errPrematureClose };
export default exported;
