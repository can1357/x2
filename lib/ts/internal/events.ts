// internal:events — the cold paths of the native EventEmitter (ADR 0200).
//
// Ported from Node.js lib/events.js. The native `EventEmitter` (internal:node/events) calls these
// when a listener leak is detected, when an `error` event without a listener carries
// something that is not an Error, and when a listener of a `captureRejections` emitter
// returns a value (`addCatch`).
//
// Copyright Joyent, Inc. and other Node contributors. MIT license.

import * as posix from "py:posix";
import * as sys from "py:sys";
import { unhandledError as unhandledErrorFor } from "internal:errors";
import { kCapture } from "internal:node/events";
import { inspect } from "internal:util/inspect";
import { SymbolFor } from "internal:primordials";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const kRejection = SymbolFor("nodejs.rejection");

/** `process.emitWarning`, or Node's default warning line on stderr before node:process exists. */
function emitWarning(warning: Dynamic): void {
	const proc = (globalThis as Dynamic).process;
	if (proc !== undefined && typeof proc.emitWarning === "function") {
		proc.emitWarning(warning);
		return;
	}
	sys.stderr.write(`(node:${posix.getpid()}) ${warning.name}: ${warning.message}\n`);
}

/** `process.nextTick` once node:process is loaded, the microtask queue otherwise. */
function nextTick(fn: (...args: Dynamic[]) => void, ...args: Dynamic[]): void {
	const proc = (globalThis as Dynamic).process;
	if (proc !== undefined && typeof proc.nextTick === "function") proc.nextTick(fn, ...args);
	else queueMicrotask(() => fn(...args));
}

/** Node's `MaxListenersExceededWarning` for `count` listeners of `type` over the limit `max`. */
export function warnMaxListeners(emitter: Dynamic, type: Dynamic, count: number, max: number): void {
	const w: Dynamic = new Error(
		`Possible EventEmitter memory leak detected. ${count} ${String(type)} listeners ` +
			`added to ${inspect(emitter, { depth: -1 })}. MaxListeners is ${max}. Use emitter.setMaxListeners() to increase limit`,
	);
	w.name = "MaxListenersExceededWarning";
	w.emitter = emitter;
	w.type = type;
	w.count = count;
	emitWarning(w);
}

/** `ERR_UNHANDLED_ERROR` for an `error` event without listeners whose value `er` is no Error. */
export function unhandledError(er: Dynamic): Error {
	let shown: Dynamic;
	try {
		shown = inspect(er);
	} catch {
		shown = er;
	}
	const err: Dynamic = unhandledErrorFor(shown);
	err.context = er;
	return err;
}

/** Node's `addCatch`: routes a rejection of `promise` back to `emitter` on a later tick. */
export function addCatch(emitter: Dynamic, promise: Dynamic, type: Dynamic, ...args: Dynamic[]): void {
	try {
		const then = promise.then;
		if (typeof then === "function") {
			then.call(promise, undefined, (err: Dynamic) => {
				nextTick(emitUnhandledRejectionOrErr, emitter, err, type, args);
			});
		}
	} catch (err) {
		emitter.emit("error", err);
	}
}

function emitUnhandledRejectionOrErr(emitter: Dynamic, err: Dynamic, type: Dynamic, args: Dynamic[]): void {
	if (typeof emitter[kRejection] === "function") {
		emitter[kRejection](err, type, ...args);
		return;
	}
	const prev = emitter[kCapture];
	try {
		emitter[kCapture] = false;
		emitter.emit("error", err);
	} finally {
		emitter[kCapture] = prev;
	}
}
