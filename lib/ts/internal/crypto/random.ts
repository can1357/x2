// internal:crypto/random — node:crypto's random APIs (randomBytes, randomFill[Sync],
// randomInt, randomUUID, getRandomValues) over Python's `posix.urandom`.
//
// Ported from Node.js lib/internal/crypto/random.js. Callback forms run the draw
// synchronously and deliver the result with `process.nextTick` semantics.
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

import * as posix from "py:posix";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { newPythonHash } from "internal:crypto/hash";
import { nextTick } from "internal:loop";
import { validateBoolean, validateFunction, validateNumber, validateObject } from "internal:validators";
import { isAnyArrayBuffer, isArrayBufferView } from "internal:crypto/util";
import { ArrayFrom, StringPrototypePadStart } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type Callback = (this: unknown, ...args: unknown[]) => void;

const kMaxInt32 = 2 ** 31 - 1;
// Node's buffer.kMaxLength (2 ** 53 - 1) exceeds int32, so the int32 bound applies.
const kMaxPossibleLength = kMaxInt32;

/** Overwrites `length` bytes of `buffer` (an ArrayBuffer or view) from byte `offset` of its storage. */
function fillRandom(buffer: ArrayBuffer | ArrayBufferView, offset: number, length: number): void {
	const target = isAnyArrayBuffer(buffer)
		? new Uint8Array(buffer, offset, length)
		: new Uint8Array(buffer.buffer, buffer.byteOffset + offset, length);
	target.set(new Uint8Array(posix.urandom(length)));
}

function assertOffset(offset: unknown, elementSize: number, length: number): number {
	validateNumber(offset, "offset");
	const bytes = (offset as number) * elementSize;
	const maxLength = Math.min(length, kMaxPossibleLength);
	if (Number.isNaN(bytes) || bytes > maxLength || bytes < 0) throw outOfRange("offset", `>= 0 && <= ${maxLength}`, bytes);
	return bytes >>> 0;
}

function assertSize(size: unknown, elementSize: number, offset: number, length: number): number {
	validateNumber(size, "size");
	const bytes = (size as number) * elementSize;
	if (Number.isNaN(bytes) || bytes > kMaxPossibleLength || bytes < 0) {
		throw outOfRange("size", `>= 0 && <= ${kMaxPossibleLength}`, bytes);
	}
	if (bytes + offset > length) throw outOfRange("size + offset", `<= ${length}`, bytes + offset);
	return bytes >>> 0;
}

function validateRandomTarget(buf: unknown): asserts buf is ArrayBuffer | ArrayBufferView {
	if (!isAnyArrayBuffer(buf) && !isArrayBufferView(buf)) throw invalidArgType("buf", ["ArrayBuffer", "ArrayBufferView"], buf);
}

export function randomBytes(size: unknown, callback?: Callback): Buffer | undefined {
	const length = assertSize(size, 1, 0, Infinity);
	if (callback !== undefined) validateFunction(callback, "callback");
	const buf = Buffer.from(posix.urandom(length));
	if (callback === undefined) return buf;
	nextTick(callback, null, buf);
	return undefined;
}

export function randomFillSync<T>(buf: T, offset: unknown = 0, size?: unknown): T {
	validateRandomTarget(buf);
	const elementSize = (buf as Dynamic).BYTES_PER_ELEMENT || 1;
	const byteOffset = assertOffset(offset, elementSize, buf.byteLength);
	const length = size === undefined ? buf.byteLength - byteOffset : assertSize(size, elementSize, byteOffset, buf.byteLength);
	if (length !== 0) fillRandom(buf, byteOffset, length);
	return buf;
}

export function randomFill(buf: unknown, offset?: unknown, size?: unknown, callback?: unknown): void {
	validateRandomTarget(buf);
	const elementSize = (buf as Dynamic).BYTES_PER_ELEMENT || 1;
	if (typeof offset === "function") {
		callback = offset;
		offset = 0;
		// `size` is an element count here; assertSize turns it into bytes.
		size = (buf as Dynamic).length;
	} else if (typeof size === "function") {
		callback = size;
		size = (buf as Dynamic).length - (offset as number);
	} else {
		validateFunction(callback, "callback");
	}
	const byteOffset = assertOffset(offset, elementSize, buf.byteLength);
	const length = size === undefined ? buf.byteLength - byteOffset : assertSize(size, elementSize, byteOffset, buf.byteLength);
	if (length === 0) {
		(callback as Callback)(null, buf);
		return;
	}
	fillRandom(buf, byteOffset, length);
	nextTick(callback as Callback, null, buf);
}

// Largest integer readable from 6 random bytes.
const RAND_MAX = 0xffff_ffff_ffff;

// Random data for randomInt; each draw consumes 6 bytes, so the size is a multiple of 6.
const randomCache = new Uint8Array(6 * 1024);
let randomCacheOffset = randomCache.length;

/** A random integer in [min, max); `randomInt(max)` and callback forms as in Node. */
export function randomInt(min: unknown, max?: unknown, callback?: unknown): number | undefined {
	const minNotSpecified = typeof max === "undefined" || typeof max === "function";
	if (minNotSpecified) {
		callback = max;
		max = min;
		min = 0;
	}
	const isSync = typeof callback === "undefined";
	if (!isSync) validateFunction(callback, "callback");
	if (!Number.isSafeInteger(min)) throw invalidArgType("min", "a safe integer", min);
	if (!Number.isSafeInteger(max)) throw invalidArgType("max", "a safe integer", max);
	const lo = min as number;
	const hi = max as number;
	if (hi <= lo) throw outOfRange("max", `greater than the value of "min" (${lo})`, hi);

	const range = hi - lo;
	if (!(range <= RAND_MAX)) throw outOfRange(`max${minNotSpecified ? "" : " - min"}`, `<= ${RAND_MAX}`, range);

	// x % range is unbiased only for x drawn uniformly below randLimit.
	const randLimit = RAND_MAX - (RAND_MAX % range);
	while (true) {
		if (randomCacheOffset === randomCache.length) {
			fillRandom(randomCache, 0, randomCache.length);
			randomCacheOffset = 0;
		}
		const c = randomCache;
		const o = randomCacheOffset;
		const x = ((((c[o] * 256 + c[o + 1]) * 256 + c[o + 2]) * 256 + c[o + 3]) * 256 + c[o + 4]) * 256 + c[o + 5];
		randomCacheOffset += 6;
		if (x < randLimit) {
			const n = (x % range) + lo;
			if (isSync) return n;
			nextTick(callback as Callback, undefined, n);
			return undefined;
		}
	}
}

const kHexBytes: string[] = ArrayFrom({ length: 256 }, (_, i) => StringPrototypePadStart(i.toString(16), 2, "0"));

function serializeUUID(buf: Uint8Array, offset: number): string {
	const h = kHexBytes;
	return (
		h[buf[offset]] +
		h[buf[offset + 1]] +
		h[buf[offset + 2]] +
		h[buf[offset + 3]] +
		"-" +
		h[buf[offset + 4]] +
		h[buf[offset + 5]] +
		"-" +
		h[(buf[offset + 6] & 0x0f) | 0x40] +
		h[buf[offset + 7]] +
		"-" +
		h[(buf[offset + 8] & 0x3f) | 0x80] +
		h[buf[offset + 9]] +
		"-" +
		h[buf[offset + 10]] +
		h[buf[offset + 11]] +
		h[buf[offset + 12]] +
		h[buf[offset + 13]] +
		h[buf[offset + 14]] +
		h[buf[offset + 15]]
	);
}

// Version 4 UUIDs are cut from batches of kBatchSize * 16 random bytes.
const kBatchSize = 128;
let uuidData: Uint8Array | undefined;
let uuidBatch = 0;

/** An RFC 4122 version 4 UUID string. */
export function randomUUID(options?: unknown): string {
	if (options !== undefined) validateObject(options, "options");
	const { disableEntropyCache = false } = (options ?? {}) as Dynamic;
	validateBoolean(disableEntropyCache, "options.disableEntropyCache");
	if (disableEntropyCache) return serializeUUID(new Uint8Array(posix.urandom(16)), 0);
	uuidData ??= new Uint8Array(16 * kBatchSize);
	if (uuidBatch === 0) fillRandom(uuidData, 0, uuidData.length);
	uuidBatch = (uuidBatch + 1) % kBatchSize;
	return serializeUUID(uuidData, uuidBatch * 16);
}

let lastTimestamp = -1;
let sequence = 0;
let logicalMs = 0;

/** RFC 9562 UUIDv7: a 48-bit millisecond timestamp and a monotonic sub-millisecond counter. */
export function randomUUIDv7(encodingOrTime?: unknown, timestamp?: unknown): string | Buffer {
	const encoding = typeof encodingOrTime === "string" ? encodingOrTime.toLowerCase() : "hex";
	const time = timestamp !== undefined || typeof encodingOrTime === "string" ? timestamp : encodingOrTime;
	const ms = time === undefined ? Date.now() : time instanceof Date ? time.getTime() : time;
	if (typeof ms !== "number") throw new TypeError(`The "timestamp" property must be of type number. Received ${typeof ms}`);
	if (!(ms >= 0 && ms <= 0xffffffffffff)) throw new RangeError(`The value of "timestamp" is out of range. It must be >= 0 and <= 281474976710655. Received ${ms}`);
	if (!Number.isInteger(ms)) throw new TypeError('The "timestamp" property must be of type integer. Received number');
	const bytes = Buffer.allocUnsafe(16);
	fillRandom(bytes, 0, bytes.length);
	if (ms !== lastTimestamp || ++sequence > 0xfff) {
		logicalMs = ms !== lastTimestamp ? ms : logicalMs + 1;
		sequence = ((bytes[6] & 7) << 8) | bytes[7];
		lastTimestamp = ms;
	}
	const view = new DataView(bytes.buffer, bytes.byteOffset, bytes.byteLength);
	view.setUint16(0, Math.floor(logicalMs / 0x100000000));
	view.setUint32(2, logicalMs);
	view.setUint16(6, 0x7000 | sequence);
	bytes[8] = 0x80 | (bytes[8] & 0x3f);
	return encodeUUID(bytes, encoding);
}

/** The namespaces `randomUUIDv5` takes by name (in any case), from RFC 9562 appendix C. */
const kNamespaces: Record<string, string> = {
	dns: "6ba7b810-9dad-11d1-80b4-00c04fd430c8",
	url: "6ba7b811-9dad-11d1-80b4-00c04fd430c8",
	oid: "6ba7b812-9dad-11d1-80b4-00c04fd430c8",
	x500: "6ba7b814-9dad-11d1-80b4-00c04fd430c8",
};
const kUUIDText = /^[0-9a-f]{8}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{4}-[0-9a-f]{12}$/i;

/** Bun's `randomUUIDv5`: the RFC 9562 name-based (SHA-1) UUID of `name` within `namespace`,
 * a UUID string, one of the RFC namespace names, or its 16 bytes.
 * @throws {TypeError} `ERR_INVALID_ARG_TYPE` for a `name` or `namespace` that is not a string
 * or bytes, `ERR_INVALID_ARG_VALUE` for a namespace that is no UUID. */
export function randomUUIDv5(name: unknown, namespace: unknown, encoding?: unknown): string | Buffer {
	const nameBytes = uuidInput(name, "name");
	let space: Uint8Array;
	if (typeof namespace === "string") {
		const key = namespace.toLowerCase();
		const text = Object.hasOwn(kNamespaces, key) ? kNamespaces[key] : namespace;
		if (!kUUIDText.test(text)) throw codedError("ERR_INVALID_ARG_VALUE", "Invalid UUID format for namespace", TypeError);
		space = Buffer.from(text.replaceAll("-", ""), "hex");
	} else {
		space = uuidInput(namespace, "namespace");
		if (space.byteLength !== 16) throw codedError("ERR_INVALID_ARG_VALUE", "Namespace must be exactly 16 bytes", TypeError);
	}
	const sha1 = newPythonHash("sha1");
	sha1.update(space);
	sha1.update(nameBytes);
	const bytes = Buffer.from(sha1.digest()).subarray(0, 16);
	bytes[6] = 0x50 | (bytes[6] & 0x0f);
	bytes[8] = 0x80 | (bytes[8] & 0x3f);
	return encodeUUID(bytes, typeof encoding === "string" ? encoding.toLowerCase() : "hex");
}

/** `value`'s bytes for a UUID: a string's UTF-8, or a buffer's or view's bytes in place. */
function uuidInput(value: unknown, name: string): Uint8Array {
	if (typeof value === "string") return Buffer.from(value, "utf8");
	if (isAnyArrayBuffer(value)) return new Uint8Array(value as ArrayBuffer);
	if (isArrayBufferView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	throw codedError("ERR_INVALID_ARG_TYPE", `${name} must be a string, ArrayBuffer or ArrayBufferView`, TypeError);
}

/** A UUID's 16 bytes as Bun's `randomUUIDv5`/`v7` return them: `hex` is the dashed text,
 * `buffer` the bytes, any other Buffer encoding the bytes in it. */
function encodeUUID(bytes: Buffer, encoding: string): string | Buffer {
	if (encoding === "buffer") return bytes;
	if (encoding !== "hex") {
		if (!Buffer.isEncoding(encoding)) throw new TypeError("Encoding must be one of base64, base64url, hex, or buffer");
		return bytes.toString(encoding);
	}
	const hex = bytes.toString("hex");
	return `${hex.slice(0, 8)}-${hex.slice(8, 12)}-${hex.slice(12, 16)}-${hex.slice(16, 20)}-${hex.slice(20)}`;
}

/** Web Crypto `getRandomValues`: integer typed arrays of at most 65536 bytes, filled in place. */
export function getRandomValues<T>(data: T): T {
	if (
		!isArrayBufferView(data) ||
		data instanceof DataView ||
		data instanceof Float16Array ||
		data instanceof Float32Array ||
		data instanceof Float64Array
	) {
		throw new DOMException("The data argument must be an integer-type TypedArray", "TypeMismatchError");
	}
	if (data.byteLength > 65536) throw new DOMException("The requested length exceeds 65,536 bytes", "QuotaExceededError");
	if (data.byteLength !== 0) fillRandom(data, 0, data.byteLength);
	return data;
}

export default { randomBytes, randomFillSync, randomFill, randomInt, randomUUID, getRandomValues };
