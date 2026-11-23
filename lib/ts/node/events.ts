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
// x2 differences (runtime object model, not policy):
// - A TS class is a Python type: static and instance members share one namespace.
//   The static forms `EventEmitter.once/on/listenerCount/setMaxListeners/
//   getMaxListeners` would shadow the instance methods, so they are only named
//   exports. Class statics are also readable through instances.
// - Classes cannot be called without `new`, so `EventEmitter.call(this)` style
//   inheritance is unsupported; use `class X extends EventEmitter`.
// - `defaultMaxListeners` and `captureRejections` are plain static fields (no
//   validating accessor).
// - `errorMonitor` and `captureRejectionSymbol` are symbols once the runtime has
//   `Symbol`; until then they are unique key objects (event keys are property keys,
//   so the errorMonitor key reads as the string `Symbol(events.errorMonitor)`).
// - `once()` and `on()` need the runtime's `Promise` (and `Symbol.asyncIterator` for
//   `for await`). Unhandled-error and leak-warning stack enhancement is absent
//   because errors carry no stack traces.

import * as posix from "py:posix";
import * as sys from "py:sys";
import { AbortError, invalidArgType, unhandledError } from "internal:errors";
import { inspect } from "internal:util/inspect";
import {
	validateAbortSignal,
	validateBoolean,
	validateFunction,
	validateInteger,
	validateNumber,
	validateObject,
} from "internal:validators";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Listener = (...args: Dynamic[]) => unknown;
type EventName = string | symbol | object;

const SymbolCtor: Dynamic = typeof (globalThis as Dynamic).Symbol === "function" ? (globalThis as Dynamic).Symbol : undefined;

/** Stand-in for a well-known symbol while the runtime has no `Symbol`. */
class SymbolKey {
	description: string;
	constructor(description: string) {
		this.description = description;
	}
	toString(): string {
		return `Symbol(${this.description})`;
	}
}

const kRejection: Dynamic = SymbolCtor === undefined ? new SymbolKey("nodejs.rejection") : SymbolCtor.for("nodejs.rejection");
const kErrorMonitor: Dynamic = SymbolCtor === undefined ? new SymbolKey("events.errorMonitor") : SymbolCtor("events.errorMonitor");
const kCapture: Dynamic = SymbolCtor === undefined ? new SymbolKey("kCapture") : SymbolCtor("kCapture");

let defaultMaxListeners = 10;

/** `process.nextTick` once node:process is loaded, the microtask queue otherwise. */
function nextTick(fn: Listener, ...args: Dynamic[]): void {
	const proc = (globalThis as Dynamic).process;
	if (proc !== undefined && typeof proc.nextTick === "function") proc.nextTick(fn, ...args);
	else (globalThis as Dynamic).queueMicrotask(() => fn(...args));
}

/** `process.emitWarning`, or Node's default warning line on stderr before node:process exists. */
function emitWarning(warning: Dynamic): void {
	const proc = (globalThis as Dynamic).process;
	if (proc !== undefined && typeof proc.emitWarning === "function") {
		proc.emitWarning(warning);
		return;
	}
	sys.stderr.write(`(x2:${posix.getpid()}) ${warning.name}: ${warning.message}\n`);
}

function addCatch(emitter: Dynamic, promise: Dynamic, type: EventName, args: Dynamic[]): void {
	try {
		const then = promise.then;
		if (typeof then === "function") {
			then.call(promise, undefined, (err: Dynamic) => {
				nextTick(() => emitUnhandledRejectionOrErr(emitter, err, type, args));
			});
		}
	} catch (err) {
		emitter.emit("error", err);
	}
}

function emitUnhandledRejectionOrErr(emitter: Dynamic, err: Dynamic, type: EventName, args: Dynamic[]): void {
	if (typeof emitter[kRejection] === "function") {
		emitter[kRejection](err, type, ...args);
	} else {
		const prev = emitter[kCapture];
		try {
			emitter[kCapture] = false;
			emitter.emit("error", err);
		} finally {
			emitter[kCapture] = prev;
		}
	}
}

function addListenerImpl(emitter: Dynamic, type: EventName, listener: Listener, prepend: boolean): Dynamic {
	if (typeof listener !== "function") validateFunction(listener, "listener");
	let events = emitter._events;
	let existing: Dynamic;
	if (events === undefined) {
		events = emitter._events = Object.create(null);
		emitter._eventsCount = 0;
	} else {
		if (events.newListener !== undefined) {
			emitter.emit("newListener", type, (listener as Dynamic).listener ?? listener);
			events = emitter._events;
		}
		existing = events[type as Dynamic];
	}

	if (existing === undefined) {
		events[type as Dynamic] = listener;
		++emitter._eventsCount;
	} else {
		if (typeof existing === "function") {
			existing = prepend ? [listener, existing] : [existing, listener];
			events[type as Dynamic] = existing;
		} else if (prepend) {
			existing.unshift(listener);
		} else {
			existing.push(listener);
		}
		const m = emitter.getMaxListeners();
		if (m > 0 && existing.length > m && !existing.warned) {
			existing.warned = true;
			const w: Dynamic = new Error(
				`Possible EventEmitter memory leak detected. ${existing.length} ${String(type)} listeners ` +
					`added to ${inspect(emitter, { depth: -1 })}. MaxListeners is ${m}. Use emitter.setMaxListeners() to increase limit`,
			);
			w.name = "MaxListenersExceededWarning";
			w.emitter = emitter;
			w.type = type;
			w.count = existing.length;
			emitWarning(w);
		}
	}
	return emitter;
}

export class EventEmitter {
	static defaultMaxListeners = 10;
	static captureRejections = false;
	static usingDomains = false;
	static captureRejectionSymbol: Dynamic = kRejection;
	static errorMonitor: Dynamic = kErrorMonitor;

	_events: Dynamic;
	_eventsCount: number;
	_maxListeners: number | undefined;
	[kCapture]: boolean;

	constructor(opts?: { captureRejections?: boolean }) {
		this._events = Object.create(null);
		this._eventsCount = 0;
		this._maxListeners = undefined;
		if (opts !== undefined && opts !== null && opts.captureRejections) {
			validateBoolean(opts.captureRejections, "options.captureRejections");
			this[kCapture] = Boolean(opts.captureRejections);
		} else {
			this[kCapture] = EventEmitter.captureRejections;
		}
	}

	/** Increases the max listeners of the event emitter. */
	setMaxListeners(n: number): this {
		validateNumber(n, "setMaxListeners", 0);
		this._maxListeners = n;
		return this;
	}

	/** Returns the current max listener value for the event emitter. */
	getMaxListeners(): number {
		return this._maxListeners === undefined ? EventEmitter.defaultMaxListeners : this._maxListeners;
	}

	/** Synchronously calls each of the listeners registered for the event. */
	emit(type: EventName, a1?: Dynamic, a2?: Dynamic): boolean {
		const events = this._events;
		const argc = arguments.length - 1;
		if (type === "error") {
			let doError = true;
			if (events !== undefined) {
				if (events[kErrorMonitor] !== undefined) {
					if (argc <= 0) this.emit(kErrorMonitor);
					else if (argc === 1) this.emit(kErrorMonitor, a1);
					else if (argc === 2) this.emit(kErrorMonitor, a1, a2);
					else {
						const rest: Dynamic[] = [kErrorMonitor];
						for (let i = 1; i < arguments.length; i++) rest.push(arguments[i]);
						this.emit.apply(this, rest as Dynamic);
					}
				}
				doError = events.error === undefined;
			}
			if (doError) {
				const er: Dynamic = argc > 0 ? a1 : undefined;
				if (er instanceof Error) {
					throw er; // Unhandled 'error' event
				}
				let stringifiedEr: Dynamic;
				try {
					stringifiedEr = inspect(er);
				} catch {
					stringifiedEr = er;
				}
				const err: Dynamic = unhandledError(stringifiedEr);
				err.context = er;
				throw err; // Unhandled 'error' event
			}
		} else if (events === undefined) {
			return false;
		}

		const handler = events[type as Dynamic];
		if (handler === undefined) return false;
		const capture = this[kCapture];
		if (typeof handler === "function") {
			let result: Dynamic;
			if (argc === 0) {
				result = handler.call(this);
				if (capture && result !== undefined && result !== null) addCatch(this, result, type, []);
			} else if (argc === 1) {
				result = handler.call(this, a1);
				if (capture && result !== undefined && result !== null) addCatch(this, result, type, [a1]);
			} else if (argc === 2) {
				result = handler.call(this, a1, a2);
				if (capture && result !== undefined && result !== null) addCatch(this, result, type, [a1, a2]);
			} else {
				const args: Dynamic[] = [];
				for (let i = 1; i < arguments.length; i++) args.push(arguments[i]);
				result = handler.apply(this, args);
				if (capture && result !== undefined && result !== null) addCatch(this, result, type, args);
			}
		} else {
			// Listeners added or removed while emitting do not affect this emit.
			const listeners = handler.slice();
			const len = listeners.length;
			let args: Dynamic[] | null = null;
			if (argc > 2) {
				args = [];
				for (let i = 1; i < arguments.length; i++) args.push(arguments[i]);
			}
			for (let i = 0; i < len; ++i) {
				const fn = listeners[i];
				let result: Dynamic;
				if (argc === 0) {
					result = fn.call(this);
					if (capture && result !== undefined && result !== null) addCatch(this, result, type, []);
				} else if (argc === 1) {
					result = fn.call(this, a1);
					if (capture && result !== undefined && result !== null) addCatch(this, result, type, [a1]);
				} else if (argc === 2) {
					result = fn.call(this, a1, a2);
					if (capture && result !== undefined && result !== null) addCatch(this, result, type, [a1, a2]);
				} else {
					result = fn.apply(this, args);
					if (capture && result !== undefined && result !== null) addCatch(this, result, type, args as Dynamic[]);
				}
			}
		}
		return true;
	}

	/** Adds a listener to the event emitter. */
	addListener(type: EventName, listener: Listener): this {
		return addListenerImpl(this, type, listener, false);
	}

	on(type: EventName, listener: Listener): this {
		return addListenerImpl(this, type, listener, false);
	}

	/** Adds the `listener` function to the beginning of the listeners array. */
	prependListener(type: EventName, listener: Listener): this {
		return addListenerImpl(this, type, listener, true);
	}

	/** Adds a one-time `listener` function to the event emitter. */
	once(type: EventName, listener: Listener): this {
		if (typeof listener !== "function") validateFunction(listener, "listener");
		this.on(type, onceWrap(this, type, listener));
		return this;
	}

	/** Adds a one-time `listener` function to the beginning of the listeners array. */
	prependOnceListener(type: EventName, listener: Listener): this {
		if (typeof listener !== "function") validateFunction(listener, "listener");
		this.prependListener(type, onceWrap(this, type, listener));
		return this;
	}

	/** Removes the specified `listener` from the listeners array. */
	removeListener(type: EventName, listener: Listener): this {
		if (typeof listener !== "function") validateFunction(listener, "listener");
		const events = this._events;
		if (events === undefined) return this;
		const list = events[type as Dynamic];
		if (list === undefined) return this;

		if (list === listener || list.listener === listener) {
			this._eventsCount -= 1;
			if (this._eventsCount === 0) this._events = Object.create(null);
			else delete events[type as Dynamic];
			if (events.removeListener !== undefined) this.emit("removeListener", type, list.listener || listener);
		} else if (typeof list !== "function") {
			let position = -1;
			for (let i = list.length - 1; i >= 0; i--) {
				if (list[i] === listener || list[i].listener === listener) {
					position = i;
					break;
				}
			}
			if (position < 0) return this;
			if (position === 0) list.shift();
			else list.splice(position, 1);
			if (list.length === 1) {
				events[type as Dynamic] = list[0];
			}
			if (events.removeListener !== undefined) this.emit("removeListener", type, listener);
		}
		return this;
	}

	off(type: EventName, listener: Listener): this {
		return this.removeListener(type, listener);
	}

	/** Removes all listeners, or those of the specified `type`. */
	removeAllListeners(...typeArgs: EventName[]): this {
		const events = this._events;
		if (events === undefined) return this;
		const type = typeArgs[0];

		if (events.removeListener === undefined) {
			if (typeArgs.length === 0) {
				this._events = Object.create(null);
				this._eventsCount = 0;
			} else if (events[type as Dynamic] !== undefined) {
				if (--this._eventsCount === 0) this._events = Object.create(null);
				else delete events[type as Dynamic];
			}
			return this;
		}

		if (typeArgs.length === 0) {
			for (const key of Object.keys(events)) {
				if (key === "removeListener") continue;
				this.removeAllListeners(key);
			}
			this.removeAllListeners("removeListener");
			this._events = Object.create(null);
			this._eventsCount = 0;
			return this;
		}

		const listeners = events[type as Dynamic];
		if (typeof listeners === "function") {
			this.removeListener(type, listeners);
		} else if (listeners !== undefined) {
			for (let i = listeners.length - 1; i >= 0; i--) this.removeListener(type, listeners[i]);
		}
		return this;
	}

	/** A copy of the listeners for `type` (once-wrappers unwrapped). */
	listeners(type: EventName): Listener[] {
		return listenersOf(this, type, true);
	}

	/** A copy of the listeners for `type`, including once-wrappers. */
	rawListeners(type: EventName): Listener[] {
		return listenersOf(this, type, false);
	}

	/** The number of listeners for `type` (matching `listener` when given). */
	listenerCount(type: EventName, listener?: Listener): number {
		const events = this._events;
		if (events !== undefined) {
			const evlistener = events[type as Dynamic];
			if (typeof evlistener === "function") {
				if (listener != null) return listener === evlistener || listener === evlistener.listener ? 1 : 0;
				return 1;
			} else if (evlistener !== undefined) {
				if (listener != null) {
					let matching = 0;
					for (let i = 0, l = evlistener.length; i < l; i++) {
						if (evlistener[i] === listener || evlistener[i].listener === listener) matching++;
					}
					return matching;
				}
				return evlistener.length;
			}
		}
		return 0;
	}

	/** The event names that have listeners. */
	eventNames(): string[] {
		return this._eventsCount > 0 ? Object.keys(this._events) : [];
	}
}

/** Node's `EventEmitter.init(opts)`: (re)initializes the listener table of `target`. */
function init(this: Dynamic, opts?: { captureRejections?: boolean }): void {
	if (opts?.captureRejections) {
		validateBoolean(opts.captureRejections, "options.captureRejections");
		this[kCapture] = Boolean(opts.captureRejections);
	} else {
		this[kCapture] = EventEmitter.captureRejections;
	}
	if (this._events === undefined) {
		this._events = Object.create(null);
		this._eventsCount = 0;
	}
	this._maxListeners = this._maxListeners || undefined;
}

function onceWrap(target: EventEmitter, type: EventName, listener: Listener): Listener {
	let fired = false;
	const wrapped: Dynamic = (...args: Dynamic[]) => {
		if (!fired) {
			target.removeListener(type, wrapped);
			fired = true;
			return listener.apply(target, args);
		}
	};
	wrapped.listener = listener;
	return wrapped;
}

function listenersOf(target: EventEmitter, type: EventName, unwrap: boolean): Listener[] {
	const events = target._events;
	if (events === undefined) return [];
	const evlistener = events[type as Dynamic];
	if (evlistener === undefined) return [];
	if (typeof evlistener === "function") return unwrap ? [evlistener.listener || evlistener] : [evlistener];
	const ret = evlistener.slice();
	if (unwrap) {
		for (let i = 0; i < ret.length; ++i) {
			const orig = ret[i].listener;
			if (typeof orig === "function") ret[i] = orig;
		}
	}
	return ret;
}

/** Sets the max listeners of `eventTargets`, or the process-wide default when none are given. */
export function setMaxListeners(n = defaultMaxListeners, ...eventTargets: Dynamic[]): void {
	validateNumber(n, "setMaxListeners", 0);
	if (eventTargets.length === 0) {
		defaultMaxListeners = n;
		EventEmitter.defaultMaxListeners = n;
		return;
	}
	for (let i = 0; i < eventTargets.length; i++) {
		const target = eventTargets[i];
		if (typeof target.setMaxListeners === "function") target.setMaxListeners(n);
		else throw invalidArgType("eventTargets", ["EventEmitter", "EventTarget"], target);
	}
}

/** The max listeners of an emitter. */
export function getMaxListeners(emitterOrTarget: Dynamic): number {
	if (typeof emitterOrTarget?.getMaxListeners === "function") return emitterOrTarget.getMaxListeners();
	throw invalidArgType("emitter", ["EventEmitter", "EventTarget"], emitterOrTarget);
}

/** A copy of the listeners for `type` of an emitter. */
export function getEventListeners(emitterOrTarget: Dynamic, type: EventName): Listener[] {
	if (typeof emitterOrTarget.listeners === "function") return emitterOrTarget.listeners(type);
	throw invalidArgType("emitter", ["EventEmitter", "EventTarget"], emitterOrTarget);
}

/** The number of listeners for `type` (deprecated `EventEmitter.listenerCount`). */
export function listenerCount(emitterOrTarget: Dynamic, type: EventName): number {
	if (typeof emitterOrTarget.listenerCount === "function") return emitterOrTarget.listenerCount(type);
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
		(globalThis as Dynamic).queueMicrotask(() => listener());
	} else {
		signal.addEventListener("abort", listener, { once: true });
		remove = () => signal.removeEventListener("abort", listener);
	}
	const disposable: Dynamic = Object.create(null);
	disposable.dispose = () => remove?.();
	if (SymbolCtor !== undefined && SymbolCtor.dispose !== undefined) disposable[SymbolCtor.dispose] = disposable.dispose;
	return disposable;
}

/** Resolves with the arguments of the next `name` event; rejects on `'error'` or abort. */
export async function once(emitter: Dynamic, name: EventName, options: Dynamic = Object.create(null)): Promise<Dynamic[]> {
	validateObject(options, "options");
	const signal = options.signal;
	validateAbortSignal(signal, "options.signal");
	if (signal?.aborted) throw new AbortError(undefined, { cause: signal.reason });
	return new Promise((resolve: Dynamic, reject: Dynamic) => {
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
	});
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

	const PromiseCtor: Dynamic = (globalThis as Dynamic).Promise;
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
		return PromiseCtor.resolve(doneResult);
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
				return PromiseCtor.resolve({ value, done: false });
			}
			if (error) {
				const p = PromiseCtor.reject(error);
				error = null;
				return p;
			}
			if (finished) return closeHandler();
			return new PromiseCtor((resolve: Dynamic, reject: Dynamic) => {
				unconsumedPromises.push({ resolve, reject });
			});
		},
		return(): Dynamic {
			return closeHandler();
		},
		throw(err: Dynamic): void {
			if (!err || !(err instanceof Error)) throw invalidArgType("EventEmitter.AsyncIterator", "Error", err);
			errorHandler(err);
		},
	};
	if (SymbolCtor !== undefined && SymbolCtor.asyncIterator !== undefined) {
		iterator[SymbolCtor.asyncIterator] = () => iterator;
	}

	listen(emitter, event, eventHandler);
	if (event !== "error" && typeof emitter.on === "function") listen(emitter, "error", errorHandler);
	const closeEvents = options.close;
	if (closeEvents?.length) {
		for (let i = 0; i < closeEvents.length; i++) listen(emitter, closeEvents[i], closeHandler);
	}
	if (signal) abortDisposable = addAbortListener(signal, () => errorHandler(new AbortError(undefined, { cause: signal?.reason })));
	return iterator;
}

/** The emitter class doubles as the module object of CommonJS-style `require("events")`. */
const EventEmitterClass: Dynamic = EventEmitter;
EventEmitterClass.EventEmitter = EventEmitter;
EventEmitterClass.init = init;
EventEmitterClass.getEventListeners = getEventListeners;
EventEmitterClass.addAbortListener = addAbortListener;

export const errorMonitor: Dynamic = kErrorMonitor;
export const captureRejectionSymbol: Dynamic = kRejection;
export { init };

export default EventEmitter;
