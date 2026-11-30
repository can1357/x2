// node:events — Node's EventEmitter.
//
// Ported from Node.js lib/events.js and lib/internal/events/abort_listener.js.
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
// The class and its methods are natives (internal:node/events, ADR 0200). This module adds the
// helpers built from promises, async iterators and abort signals, and the module
// functions that also accept an EventTarget. x2 differences:
// - Unhandled-error and leak-warning stack enhancement is absent.

import { AbortError, invalidArgType } from "internal:errors";
import { eventTargetListeners, isEventTarget } from "internal:event-target";
import { EventEmitter, kErrorMonitor } from "internal:node/events";
import { validateAbortSignal, validateFunction, validateInteger, validateNumber, validateObject } from "internal:validators";
import { SymbolFor } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Listener = (...args: Dynamic[]) => unknown;
type EventName = string | symbol;

const kRejection: symbol = SymbolFor("nodejs.rejection");
const kMaxEventTargetListeners: symbol = EventEmitter.kMaxEventTargetListeners;
const kMaxEventTargetListenersWarned: symbol = EventEmitter.kMaxEventTargetListenersWarned;

/** Sets the max listeners of `eventTargets`, or the process-wide default when none are given. */
export function setMaxListeners(n: number = EventEmitter.defaultMaxListeners, ...eventTargets: Dynamic[]): void {
	validateNumber(n, "setMaxListeners", 0);
	if (eventTargets.length === 0) {
		EventEmitter.defaultMaxListeners = n;
		return;
	}
	for (let i = 0; i < eventTargets.length; i++) {
		const target = eventTargets[i];
		if (isEventTarget(target)) {
			target[kMaxEventTargetListeners] = n;
			target[kMaxEventTargetListenersWarned] = false;
		} else if (typeof target.setMaxListeners === "function") {
			target.setMaxListeners(n);
		} else {
			throw invalidArgType("eventTargets", ["EventEmitter", "EventTarget"], target);
		}
	}
}

/** The max listeners of an emitter or EventTarget. */
export function getMaxListeners(emitterOrTarget: Dynamic): number {
	if (typeof emitterOrTarget?.getMaxListeners === "function") return emitterOrTarget.getMaxListeners();
	if (typeof emitterOrTarget?.[kMaxEventTargetListeners] === "number") return emitterOrTarget[kMaxEventTargetListeners];
	throw invalidArgType("emitter", ["EventEmitter", "EventTarget"], emitterOrTarget);
}

/** A copy of the listeners for `type` of an emitter or EventTarget. */
export function getEventListeners(emitterOrTarget: Dynamic, type: EventName): Listener[] {
	if (typeof emitterOrTarget.listeners === "function") return emitterOrTarget.listeners(type);
	if (isEventTarget(emitterOrTarget)) return eventTargetListeners(emitterOrTarget, type as string) as Listener[];
	throw invalidArgType("emitter", ["EventEmitter", "EventTarget"], emitterOrTarget);
}

/** The number of listeners for `type` of an emitter or EventTarget. */
export function listenerCount(emitterOrTarget: Dynamic, type: EventName): number {
	if (typeof emitterOrTarget.listenerCount === "function") return emitterOrTarget.listenerCount(type);
	if (isEventTarget(emitterOrTarget)) return eventTargetListeners(emitterOrTarget, type as string).length;
	throw invalidArgType("emitter", ["EventEmitter", "EventTarget"], emitterOrTarget);
}

function removeListenerAgnostic(emitter: Dynamic, name: EventName, listener: Listener, flags?: Dynamic): void {
	if (typeof emitter.removeListener === "function") emitter.removeListener(name, listener);
	else if (typeof emitter.removeEventListener === "function") emitter.removeEventListener(name, listener, flags);
	else throw invalidArgType("emitter", "EventEmitter", emitter);
}

function addListenerAgnostic(emitter: Dynamic, name: EventName, listener: Listener, flags?: Dynamic): void {
	if (typeof emitter.on === "function") {
		if (flags?.once) emitter.once(name, listener);
		else emitter.on(name, listener);
	} else if (typeof emitter.addEventListener === "function") {
		emitter.addEventListener(name, listener, flags);
	} else {
		throw invalidArgType("emitter", "EventEmitter", emitter);
	}
}

/**
 * Calls `listener` once `signal` aborts (on the next microtask if it already has).
 * Returns a disposable whose `[Symbol.dispose]()` (and `dispose()`) removes the listener.
 */
export function addAbortListener(signal: Dynamic, listener: Listener): Dynamic {
	if (signal === undefined) throw invalidArgType("signal", "AbortSignal", signal);
	validateAbortSignal(signal, "signal");
	validateFunction(listener, "listener");
	let remove: (() => void) | undefined;
	if (signal.aborted) {
		queueMicrotask(() => listener());
	} else {
		signal.addEventListener("abort", listener, { once: true });
		remove = () => signal.removeEventListener("abort", listener);
	}
	const disposable: Dynamic = Object.create(null);
	disposable.dispose = () => remove?.();
	disposable[Symbol.dispose] = disposable.dispose;
	return disposable;
}

/** Resolves with the arguments of the next `name` event; rejects on `'error'` or abort. */
export async function once(emitter: Dynamic, name: EventName, options: Dynamic = Object.create(null)): Promise<Dynamic[]> {
	validateObject(options, "options");
	const signal = options.signal;
	validateAbortSignal(signal, "options.signal");
	if (signal?.aborted) throw new AbortError(undefined, { cause: signal.reason });
	const { promise, resolve, reject } = Promise.withResolvers<Dynamic[]>();
	const errorListener = (err: Dynamic) => {
		emitter.removeListener(name, resolver);
		if (signal != null) removeListenerAgnostic(signal, "abort", abortListener);
		reject(err);
	};
	const resolver = (...args: Dynamic[]) => {
		if (typeof emitter.removeListener === "function") emitter.removeListener("error", errorListener);
		if (signal != null) removeListenerAgnostic(signal, "abort", abortListener);
		resolve(args);
	};
	const abortListener = () => {
		removeListenerAgnostic(emitter, name, resolver);
		removeListenerAgnostic(emitter, "error", errorListener);
		reject(new AbortError(undefined, { cause: signal?.reason }));
	};
	addListenerAgnostic(emitter, name, resolver, { once: true });
	if (name !== "error" && typeof emitter.once === "function") emitter.once("error", errorListener);
	if (signal != null) addListenerAgnostic(signal, "abort", abortListener, { once: true });
	return promise;
}

/**
 * An async iterator over `event` events (`[args...]` per event). Options: `signal`,
 * `close` (event names that end iteration), `highWaterMark`/`lowWaterMark`
 * (pause/resume the emitter around the queue size).
 */
export function on(emitter: Dynamic, event: EventName, options: Dynamic = Object.create(null)): Dynamic {
	validateObject(options, "options");
	const signal = options.signal;
	validateAbortSignal(signal, "options.signal");
	if (signal?.aborted) throw new AbortError(undefined, { cause: signal.reason });
	const highWatermark = options.highWaterMark ?? options.highWatermark ?? Number.MAX_SAFE_INTEGER;
	validateInteger(highWatermark, "options.highWaterMark", 1);
	const lowWatermark = options.lowWaterMark ?? options.lowWatermark ?? 1;
	validateInteger(lowWatermark, "options.lowWaterMark", 1);

	const unconsumedEvents: Dynamic[] = [];
	const unconsumedPromises: { resolve: Dynamic; reject: Dynamic }[] = [];
	let paused = false;
	let error: Dynamic = null;
	let finished = false;
	const registered: [Dynamic, EventName, Listener][] = [];
	let abortDisposable: Dynamic = null;

	const closeHandler = (): Dynamic => {
		abortDisposable?.dispose();
		while (registered.length > 0) {
			const entry = registered.pop() as [Dynamic, EventName, Listener];
			removeListenerAgnostic(entry[0], entry[1], entry[2]);
		}
		finished = true;
		paused = false;
		const doneResult = { value: undefined, done: true };
		while (unconsumedPromises.length > 0) (unconsumedPromises.shift() as Dynamic).resolve(doneResult);
		return Promise.resolve(doneResult);
	};
	const errorHandler = (err: Dynamic): void => {
		if (unconsumedPromises.length === 0) error = err;
		else (unconsumedPromises.shift() as Dynamic).reject(err);
		closeHandler();
	};
	const eventHandler = (...args: Dynamic[]): void => {
		if (unconsumedPromises.length === 0) {
			unconsumedEvents.push(args);
			if (!paused && unconsumedEvents.length > highWatermark) {
				paused = true;
				emitter.pause();
			}
		} else {
			(unconsumedPromises.shift() as Dynamic).resolve({ value: args, done: false });
		}
	};
	const listen = (target: Dynamic, name: EventName, handler: Listener): void => {
		addListenerAgnostic(target, name, handler);
		registered.push([target, name, handler]);
	};

	const iterator: Dynamic = {
		next(): Dynamic {
			if (unconsumedEvents.length > 0) {
				const value = unconsumedEvents.shift();
				if (paused && unconsumedEvents.length < lowWatermark) {
					emitter.resume();
					paused = false;
				}
				return Promise.resolve({ value, done: false });
			}
			if (error) {
				const p = Promise.reject(error);
				error = null;
				return p;
			}
			if (finished) return closeHandler();
			const { promise, resolve, reject } = Promise.withResolvers();
			unconsumedPromises.push({ resolve, reject });
			return promise;
		},
		return(): Dynamic {
			return closeHandler();
		},
		throw(err: Dynamic): void {
			if (!err || !(err instanceof Error)) throw invalidArgType("EventEmitter.AsyncIterator", "Error", err);
			errorHandler(err);
		},
		[Symbol.asyncIterator]() {
			return iterator;
		},
	};

	listen(emitter, event, eventHandler);
	if (event !== "error" && typeof emitter.on === "function") listen(emitter, "error", errorHandler);
	const closeEvents = options.close;
	if (closeEvents?.length) {
		for (let i = 0; i < closeEvents.length; i++) listen(emitter, closeEvents[i], closeHandler);
	}
	if (signal) abortDisposable = addAbortListener(signal, () => errorHandler(new AbortError(undefined, { cause: signal?.reason })));
	return iterator;
}

// The class doubles as the module object of CommonJS `require("events")`, as Node's
// `module.exports = EventEmitter` makes it.
EventEmitter.addAbortListener = addAbortListener;
EventEmitter.once = once;
EventEmitter.on = on;
EventEmitter.getEventListeners = getEventListeners;
EventEmitter.getMaxListeners = getMaxListeners;
EventEmitter.listenerCount = listenerCount;
EventEmitter.setMaxListeners = setMaxListeners;

export const errorMonitor: symbol = kErrorMonitor;
export const captureRejectionSymbol: symbol = kRejection;
export const init: Dynamic = EventEmitter.init;
export const defaultMaxListeners: number = EventEmitter.defaultMaxListeners;
export { EventEmitter };
export default EventEmitter;
