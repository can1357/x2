// internal:webstreams/util — helpers shared by the WHATWG Streams classes, the Blob and the
// Fetch body classes: WebIDL member attributes, promise records, Bun's error shapes and the
// byte-source conversions every consumer of `BufferSource | string` chunks needs.

import * as codec from "internal:buffer";
import { codedError, invalidArgType, invalidThis } from "internal:errors";
import { ObjectCreate, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetPrototypeOf, ObjectHasOwn, ObjectPrototype, ObjectSetPrototypeOf, SymbolCtor, SymbolFor } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
export type Dynamic = any;

/** A promise with its resolving functions and whether it settled. */
export interface Deferred<T> {
	promise: Promise<T>;
	resolve: (value: T) => void;
	reject: (reason: unknown) => void;
	settled: boolean;
}

export function deferred<T>(): Deferred<T> {
	const { promise, resolve, reject } = Promise.withResolvers<T>();
	const record: Deferred<T> = {
		promise,
		settled: false,
		resolve(value: T) {
			if (record.settled) return;
			record.settled = true;
			resolve(value);
		},
		reject(reason: unknown) {
			if (record.settled) return;
			record.settled = true;
			reject(reason);
		},
	};
	return record;
}

// This module and the stream constructors may load after guest code has replaced globals,
// static methods or descriptor fields: they use the realm's own intrinsics.
const defineOwn = ObjectDefineProperty;
const getOwn = ObjectGetOwnPropertyDescriptor;
const setPrototype = ObjectSetPrototypeOf;
export const streamSymbol = SymbolCtor;
export const streamSymbolFor = SymbolFor;
export const streamAsyncIterator = Symbol.asyncIterator;
const streamTag = Symbol.toStringTag;
export const createStreamObject = ObjectCreate;
export const asyncIteratorBase = (() => {
	let proto = ObjectGetPrototypeOf((async function* () {})());
	while (proto !== null && !ObjectHasOwn(proto, streamAsyncIterator)) proto = ObjectGetPrototypeOf(proto);
	return proto ?? ObjectPrototype;
})();

/** Install an internal descriptor without consulting guest properties on Object.prototype. */
export function defineStreamProperty(target: object, key: PropertyKey, descriptor: PropertyDescriptor): void {
	defineOwn(target, key, setPrototype(descriptor, null));
}

const noop = (): void => {};

/** Marks `promise` as handled, so its rejection is not reported as unhandled. */
export function markHandled(promise: Promise<unknown>): void {
	promise.then(undefined, noop);
}

/** A rejected promise that is already marked handled when `handled` is set. */
export function rejected<T>(reason: unknown, handled = false): Promise<T> {
	const promise = Promise.reject(reason) as Promise<T>;
	if (handled) markHandled(promise);
	return promise;
}

/** `PerformPromiseThen(promise, onFulfilled, onRejected)` without exposing a result. */
export function uponPromise<T>(promise: Promise<T>, onFulfilled?: (value: T) => void, onRejected?: (reason: unknown) => void): void {
	promise.then(onFulfilled, onRejected).then(undefined, rethrowAsync);
}

function rethrowAsync(error: unknown): void {
	queueMicrotask(() => {
		throw error;
	});
}

/** Calls `method` on `receiver` and converts its result or exception to a promise. */
export function promiseCall(method: Dynamic, receiver: unknown, ...args: unknown[]): Promise<Dynamic> {
	if (method === undefined) return Promise.resolve(undefined);
	try {
		return Promise.resolve(method.apply(receiver, args));
	} catch (error) {
		return Promise.reject(error);
	}
}

/** `TypeError [ERR_INVALID_STATE]: Invalid state: <message>`. */
export function invalidState(message: string): Error {
	return codedError("ERR_INVALID_STATE", `Invalid state: ${message}`, TypeError);
}

/** `TypeError [ERR_ILLEGAL_CONSTRUCTOR]`, for the interfaces scripts cannot construct. */
export function illegalConstructor(message = "Illegal constructor"): Error {
	return codedError("ERR_ILLEGAL_CONSTRUCTOR", message, TypeError);
}

export { invalidArgType, invalidThis };

/** `TypeError [ERR_MISSING_ARGS]: Not enough arguments`, WebIDL's arity error in Bun. */
export function notEnoughArguments(): Error {
	return codedError("ERR_MISSING_ARGS", "Not enough arguments", TypeError);
}

/** `<Interface>.prototype.<method> can only be called on a <Interface>`. */
export function wrongReceiver(owner: string, method: string): TypeError {
	return new TypeError(`${owner}.prototype.${method} can only be called on a ${owner}`);
}

/**
 * Gives a class prototype's members the attributes WebIDL (and Bun) give them: the listed
 * methods and accessors become enumerable (`configurable` as given), and `Symbol.toStringTag`
 * is a read-only, configurable data property.
 */
export function webidl(target: Dynamic, tag: string | null, members: readonly string[], configurable = true): void {
	const proto = target.prototype;
	for (let i = 0; i < members.length; i++) {
		const key = members[i];
		const descriptor = getOwn(proto, key);
		if (descriptor === undefined) throw new Error(`webidl: ${tag}.${key} is not defined`);
		descriptor.enumerable = true;
		descriptor.configurable = configurable;
		defineStreamProperty(proto, key, descriptor);
	}
	if (tag !== null) defineStreamProperty(proto, streamTag, { value: tag, writable: false, enumerable: false, configurable: true });
}

/**
 * Redefines `keys` of `proto` in that order (each deleted and defined again, so they become
 * the last own keys), with `update` applied to each descriptor. Bun's natively implemented
 * classes list their members alphabetically with `constructor` after them.
 */
export function redefineInOrder(proto: Dynamic, keys: readonly PropertyKey[], update: (descriptor: PropertyDescriptor) => void): void {
	for (let i = 0; i < keys.length; i++) {
		const key = keys[i];
		const descriptor = getOwn(proto, key);
		if (descriptor === undefined) throw new Error(`redefineInOrder: ${String(key)} is not defined`);
		update(descriptor);
		delete proto[key];
		defineOwn(proto, key, descriptor);
	}
}

/** Renames a function (a getter's `get name`, an aliased method). */
export function setName(fn: Dynamic, name: string): void {
	defineStreamProperty(fn, "name", { value: name, writable: false, enumerable: false, configurable: true });
}

/** Sets a function's `length`, for WebIDL operations whose optional arguments TS cannot express. */
export function setLength(fn: Dynamic, length: number): void {
	defineStreamProperty(fn, "length", { value: length, writable: false, enumerable: false, configurable: true });
}

// ---------------------------------------------------------------------------------------
// Bytes.
// ---------------------------------------------------------------------------------------

/** Whether `value` is an ArrayBuffer or SharedArrayBuffer. */
export function isAnyArrayBuffer(value: unknown): value is ArrayBuffer {
	return value instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && value instanceof SharedArrayBuffer);
}

/** A `Uint8Array` over the bytes of an ArrayBuffer or view, sharing its storage. */
export function viewBytes(value: Dynamic): Uint8Array {
	if (value instanceof Uint8Array) return value;
	if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	return new Uint8Array(value);
}

/** A fresh copy of the bytes of an ArrayBuffer or view. */
export function copyBytes(value: Dynamic): Uint8Array {
	const view = viewBytes(value);
	const out = new Uint8Array(view.length);
	out.set(view);
	return out;
}

/** The UTF-8 encoding of `text` (lone surrogates become U+FFFD). */
export function utf8(text: string): Uint8Array {
	return codec.encodeUtf8(text);
}

/** The UTF-8 decoding of `bytes`, replacing malformed input; a leading BOM is dropped when `stripBom`. */
export function decodeUtf8(bytes: Uint8Array, stripBom = true): string {
	let start = 0;
	if (stripBom && bytes.length >= 3 && bytes[0] === 0xef && bytes[1] === 0xbb && bytes[2] === 0xbf) start = 3;
	return codec.decodeUtf8(bytes, start, bytes.length, false, false);
}

/** Concatenates byte chunks into one array; a single chunk is returned as is when `share`. */
export function concatBytes(chunks: readonly Uint8Array[], total = -1, share = false): Uint8Array {
	if (chunks.length === 0) return new Uint8Array(0);
	if (chunks.length === 1 && share) return chunks[0];
	let size = total;
	if (size < 0) {
		size = 0;
		for (const chunk of chunks) size += chunk.length;
	}
	const out = new Uint8Array(size);
	let offset = 0;
	for (const chunk of chunks) {
		out.set(chunk, offset);
		offset += chunk.length;
	}
	return out;
}

/** An ArrayBuffer holding exactly `bytes` (the bytes' own buffer when it is exactly theirs). */
export function exactBuffer(bytes: Uint8Array): ArrayBuffer {
	const buffer = bytes.buffer as ArrayBuffer;
	if (bytes.byteOffset === 0 && bytes.byteLength === buffer.byteLength && buffer instanceof ArrayBuffer) return buffer;
	return buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
}

/** The position of `needle` in `haystack` from `from`, or -1 (a native byte search). */
export function indexOfBytes(haystack: Uint8Array, needle: Uint8Array, from: number): number {
	return codec.indexOf(haystack, needle, from);
}

// ---------------------------------------------------------------------------------------
// Queues.
// ---------------------------------------------------------------------------------------

/** A FIFO over an array with a moving head, compacted when half of it is consumed. */
export class Queue<T> {
	items: T[] = [];
	head = 0;

	get length(): number {
		return this.items.length - this.head;
	}

	push(item: T): void {
		this.items.push(item);
	}

	peek(): T {
		return this.items[this.head];
	}

	shift(): T {
		const item = this.items[this.head];
		(this.items as Dynamic)[this.head] = undefined;
		this.head++;
		if (this.head === this.items.length) {
			this.items = [];
			this.head = 0;
		} else if (this.head > 1024 && this.head * 2 > this.items.length) {
			this.items = this.items.slice(this.head);
			this.head = 0;
		}
		return item;
	}

	unshift(item: T): void {
		if (this.head > 0) {
			this.head--;
			this.items[this.head] = item;
		} else {
			this.items.unshift(item);
		}
	}

	last(): T {
		return this.items[this.items.length - 1];
	}

	clear(): void {
		this.items = [];
		this.head = 0;
	}
}

/** A queue whose entries carry a size (the spec's "queue-with-sizes"). */
export class SizedQueue {
	values = new Queue<unknown>();
	sizes = new Queue<number>();
	total = 0;

	get length(): number {
		return this.values.length;
	}

	enqueue(value: unknown, size: number): void {
		if (typeof size !== "number" || Number.isNaN(size) || size < 0 || size === Infinity) {
			throw new RangeError("The queuing strategy's chunk size must be a non-negative, finite number");
		}
		this.values.push(value);
		this.sizes.push(size);
		this.total += size;
	}

	dequeue(): unknown {
		const size = this.sizes.shift();
		this.total -= size;
		if (this.total < 0) this.total = 0;
		return this.values.shift();
	}

	peek(): unknown {
		return this.values.peek();
	}

	reset(): void {
		this.values.clear();
		this.sizes.clear();
		this.total = 0;
	}
}

// ---------------------------------------------------------------------------------------
// Inspection.
// ---------------------------------------------------------------------------------------

const kInspect = SymbolFor("nodejs.util.inspect.custom");

/**
 * Bun's inspection of the stream classes: `Name { field: value, … }` from `describe`. The
 * method is named `anonymous` and `Symbol.toStringTag` stays the prototype's last key, as in
 * Bun.
 */
export function defineInspect(target: Dynamic, describe: (self: Dynamic) => Record<string, unknown>): void {
	const proto = target.prototype;
	const inspectMethod = [
		function (this: Dynamic, depth: number, options: Dynamic, inspect: Dynamic) {
			const fields = describe(this);
			const name = target.name;
			if (depth < 0) return `[${name}]`;
			const show = typeof inspect === "function" ? inspect : (value: unknown) => String(value);
			const nested = { ...options, depth: options?.depth == null ? null : options.depth - 1 };
			const parts: string[] = [];
			for (const key in fields) parts.push(`${key}: ${show(fields[key], nested)}`);
			return parts.length === 0 ? `${name} {}` : `${name} { ${parts.join(", ")} }`;
		},
	][0];
	setName(inspectMethod, "anonymous");
	setLength(inspectMethod, 2);
	defineStreamProperty(proto, kInspect, { value: inspectMethod, writable: true, enumerable: false, configurable: true });
	const tag = getOwn(proto, streamTag);
	if (tag !== undefined) {
		delete proto[streamTag];
		defineStreamProperty(proto, streamTag, tag);
	}
}
