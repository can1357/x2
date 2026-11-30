// internal:streams — the cold paths of the native streams (internal:node/stream, ADR 0200).
//
// Ported from Node.js lib/internal/errors.js (the stream error codes), lib/internal/streams/
// end-of-stream.js (`eosWeb`) and lib/internal/streams/add-abort-signal.js. The native
// `Readable`/`Writable` call these to make Node's coded errors, string decoders and abort
// errors, and to watch WHATWG streams in `finished`.
//
// Copyright Joyent, Inc. and other Node contributors. MIT license.

import { Buffer } from "node:buffer";
import { StringDecoder } from "node:string_decoder";
import { AbortError, codedError, invalidArgType, invalidArgValue, methodNotImplemented, outOfRange, unknownEncoding } from "internal:errors";
import { SymbolFor } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export const errPushAfterEof = (): Error => codedError("ERR_STREAM_PUSH_AFTER_EOF", "stream.push() after EOF");
export const errUnshiftAfterEnd = (): Error => codedError("ERR_STREAM_UNSHIFT_AFTER_END_EVENT", "stream.unshift() after end event");
export const errWriteAfterEnd = (): Error => codedError("ERR_STREAM_WRITE_AFTER_END", "write after end");
export const errDestroyed = (name: string): Error => codedError("ERR_STREAM_DESTROYED", `Cannot call ${name} after a stream was destroyed`);
export const errNullValues = (): Error => codedError("ERR_STREAM_NULL_VALUES", "May not write null values to stream", TypeError);
export const errMultipleCallback = (): Error => codedError("ERR_MULTIPLE_CALLBACK", "Callback called multiple times");
export const errAlreadyFinished = (name: string): Error => codedError("ERR_STREAM_ALREADY_FINISHED", `Cannot call ${name} after a stream was finished`);
export const errPrematureClose = (): Error => codedError("ERR_STREAM_PREMATURE_CLOSE", "Premature close");
export const errCannotPipe = (): Error => codedError("ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable");
export const errInvalidChunk = (chunk: unknown): Error => invalidArgType("chunk", ["string", "Buffer", "TypedArray", "DataView"], chunk);
export const errNotImplemented = (method: string): Error => methodNotImplemented(method);
export const errUnknownEncoding = (encoding: unknown): Error => unknownEncoding(encoding);
export const errHighWaterMark = (name: string, value: unknown): Error => invalidArgValue(name, value);
export const errHwmRange = (n: number): Error => outOfRange("size", "<= 1GiB", n);
export const errInvalidArgType = (name: string, expected: string | string[], actual: unknown): Error => invalidArgType(name, expected, actual);

/** `new AbortError(undefined, { cause: signal.reason })`; no cause without a signal. */
export function abortError(signal?: Dynamic): Error {
	return signal === undefined ? new AbortError() : new AbortError(undefined, { cause: signal.reason });
}

/** Node's `aggregateTwoErrors(innerError, outerError)`. */
export function aggregateTwoErrors(inner: Dynamic, outer: Dynamic): Dynamic {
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

/** `new StringDecoder(encoding)`. */
export function stringDecoder(encoding: Dynamic): Dynamic {
	return new StringDecoder(encoding);
}

/** `Buffer.from(view.buffer, view.byteOffset, view.byteLength)`: a Buffer over the bytes of an `ArrayBufferView`. */
export function viewToBuffer(view: Dynamic): Buffer {
	return Buffer.from(view.buffer, view.byteOffset, view.byteLength);
}

/** `new Set(items)`. */
export function newSet(items: Dynamic[]): Set<Dynamic> {
	return new Set(items);
}

/** `parseInt(value, 10)`. */
export function parseDecimal(value: Dynamic): number {
	return Number.parseInt(value, 10);
}

/** `value.toLowerCase()` of a string. */
export function lowerCase(value: string): string {
	return value.toLowerCase();
}

const kIsClosedPromise = SymbolFor("nodejs.webstream.isClosedPromise");

/** Node's `eosWeb`: `finished` of a WHATWG stream, through its closed promise. */
export function eosWeb(stream: Dynamic, options: Dynamic, callback: Dynamic): () => void {
	let isAborted = false;
	let called = false;
	const once = (...args: Dynamic[]) => {
		if (called) return;
		called = true;
		callback.apply(stream, args);
	};
	let finish = once;
	const signal = options.signal;
	if (signal) {
		const abort = () => {
			isAborted = true;
			finish.call(stream, new AbortError(undefined, { cause: signal.reason }));
		};
		if (signal.aborted) {
			process.nextTick(abort);
		} else {
			signal.addEventListener("abort", abort, { once: true });
			finish = (...args: Dynamic[]) => {
				signal.removeEventListener("abort", abort);
				once(...args);
			};
		}
	}
	const resolverFn = (...args: Dynamic[]) => {
		if (!isAborted) process.nextTick(() => finish.apply(stream, args));
	};
	const closed = stream[kIsClosedPromise];
	if (closed?.promise) closed.promise.then(resolverFn, resolverFn);
	else if (typeof stream.closed?.then === "function") stream.closed.then(() => resolverFn(), resolverFn);
	return () => {};
}
