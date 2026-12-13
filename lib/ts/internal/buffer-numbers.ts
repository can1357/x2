// internal:buffer-numbers — `Buffer`'s numeric accessors: `read`/`write` of 8- to 48-bit
// integers (`readUIntLE`/`BE`, `readIntLE`/`BE` take a byte length up to 6), 64-bit BigInts,
// floats and doubles in either byte order, the lowercase `Uint` aliases, and
// `swap16`/`swap32`/`swap64`.
//
// The argument checks and their errors are Node's (lib/internal/buffer.js, lib/buffer.js):
// an offset must be a number, then an integer inside the buffer (`ERR_OUT_OF_RANGE`, or
// `ERR_BUFFER_OUT_OF_BOUNDS` when the buffer is shorter than the field); a written integer
// must fit its width. Integers are written truncated toward zero, in two's complement.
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

import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { validateNumber } from "internal:validators";
import { ObjectDefineProperty, StringPrototypeIncludes, StringPrototypeReplace } from "internal:primordials";

type Bytes = Uint8Array;

// Scratch storage to move floats in and out of byte order.
const float32 = new Float32Array(1);
const float32Bytes = new Uint8Array(float32.buffer);
const float64 = new Float64Array(1);
const float64Bytes = new Uint8Array(float64.buffer);
float32[0] = -1; // 0xBF800000
const hostLittleEndian = float32Bytes[3] !== 0;

/** Node's `boundsError` for `value` against the last valid position `length`.
 * @throws {RangeError} `ERR_OUT_OF_RANGE` for a non-integer or out-of-range value,
 * `ERR_BUFFER_OUT_OF_BOUNDS` when no position is valid. */
function boundsError(value: number, length: number, type?: string): never {
	if (Math.floor(value) !== value) {
		validateNumber(value, type ?? "offset");
		throw outOfRange(type ?? "offset", "an integer", value);
	}
	if (length < 0) throw codedError("ERR_BUFFER_OUT_OF_BOUNDS", "Attempt to access memory outside buffer bounds", RangeError);
	throw outOfRange(type ?? "offset", `>= ${type ? 1 : 0} and <= ${length}`, value);
}

/** The start of the `width`-byte field at `offset` of `buf`, checked (Node's `checkBounds`). */
function field(buf: Bytes, offset: unknown, width: number): number {
	validateNumber(offset, "offset");
	const start = offset as number;
	if (buf[start] === undefined || buf[start + width - 1] === undefined) boundsError(start, buf.length - width);
	return start;
}

/** Throws unless `min <= value <= max` (Node's `checkInt` range text), then checks the field. */
function fitting(buf: Bytes, value: number | bigint, offset: unknown, width: number, min: number | bigint, max: number | bigint): number {
	if (value > max || value < min) {
		const n = typeof min === "bigint" ? "n" : "";
		let range: string;
		if (width > 4) {
			const bits = width * 8;
			range = min === 0 || min === 0n
				? `>= 0${n} and < 2${n} ** ${bits}${n}`
				: `>= -(2${n} ** ${bits - 1}${n}) and < 2${n} ** ${bits - 1}${n}`;
		} else {
			range = `>= ${min}${n} and <= ${max}${n}`;
		}
		throw outOfRange("value", range, value);
	}
	return field(buf, offset, width);
}

/** The unsigned `width`-byte integer at `offset`. */
function readUnsigned(buf: Bytes, offset: unknown, width: number, little: boolean): number {
	const start = field(buf, offset, width);
	let value = 0;
	for (let i = 0; i < width; i++) value += buf[little ? start + i : start + width - 1 - i] * 2 ** (8 * i);
	return value;
}

/** The two's complement `width`-byte integer at `offset`. */
function readSigned(buf: Bytes, offset: unknown, width: number, little: boolean): number {
	const value = readUnsigned(buf, offset, width, little);
	return value >= 2 ** (8 * width - 1) ? value - 2 ** (8 * width) : value;
}

/** Writes `value` (in `[min, max]`, truncated) as a `width`-byte integer; returns the end. */
function writeInteger(buf: Bytes, value: unknown, offset: unknown, width: number, little: boolean, min: number, max: number): number {
	const number = +(value as number);
	// Node's 8-bit writers check the offset's type before the value's range.
	if (width === 1) validateNumber(offset, "offset");
	const start = fitting(buf, number, offset, width, min, max);
	// Node stores the low 32 bits of the truncated value and, for wider fields, the bits
	// above them as `Math.floor(value * 2 ** -32)`.
	const integer = Math.trunc(number);
	const high = Math.floor(number * 2 ** -32);
	for (let i = 0; i < width; i++) {
		const byte = i < 4 ? Math.floor(integer / 2 ** (8 * i)) : Math.floor(high / 2 ** (8 * (i - 4)));
		buf[little ? start + i : start + width - 1 - i] = byte;
	}
	return start + width;
}

/** The variable-width form's byte length, checked to be 1 to 6. */
function variableWidth(byteLength: unknown): number {
	if (typeof byteLength === "number" && byteLength >= 1 && byteLength <= 6 && Number.isInteger(byteLength)) return byteLength;
	return boundsError(byteLength as number, 6, "byteLength");
}

/** The unsigned 64-bit integer at `offset`. */
function readBig(buf: Bytes, offset: unknown, little: boolean): bigint {
	const start = field(buf, offset, 8);
	const first = readUnsigned(buf, start, 4, little);
	const second = readUnsigned(buf, start + 4, 4, little);
	return little ? (BigInt(second) << 32n) | BigInt(first) : (BigInt(first) << 32n) | BigInt(second);
}

/** Writes the bigint `value` (in `[min, max]`) as 8 bytes; returns the end. */
function writeBig(buf: Bytes, value: bigint, offset: unknown, little: boolean, min: bigint, max: bigint): number {
	const start = fitting(buf, value, offset, 8, min, max);
	// Node masks the value (`value & 0xffffffffn`): a Number raises V8's mixing TypeError.
	if (typeof value !== "bigint") throw new TypeError("Cannot mix BigInt and other types, use explicit conversions");
	const bits = BigInt.asUintN(64, value);
	for (let i = 0; i < 8; i++) buf[little ? start + i : start + 7 - i] = Number((bits >> BigInt(8 * i)) & 0xffn);
	return start + 8;
}

/** The IEEE 754 float of `scratch.length` bytes at `offset`, through `scratch`. */
function readFloating(buf: Bytes, offset: unknown, scratch: Uint8Array, view: Float32Array | Float64Array, little: boolean): number {
	const width = scratch.length;
	const start = field(buf, offset, width);
	const forwards = little === hostLittleEndian;
	for (let i = 0; i < width; i++) scratch[forwards ? i : width - 1 - i] = buf[start + i];
	return view[0];
}

/** Writes `value` as an IEEE 754 float of `scratch.length` bytes; returns the end. */
function writeFloating(buf: Bytes, value: unknown, offset: unknown, scratch: Uint8Array, view: Float32Array | Float64Array, little: boolean): number {
	view[0] = +(value as number);
	const width = scratch.length;
	const start = field(buf, offset, width);
	const forwards = little === hostLittleEndian;
	for (let i = 0; i < width; i++) buf[start + i] = scratch[forwards ? i : width - 1 - i];
	return start + width;
}

/** Reverses each `width`-byte group of `buf` in place.
 * @throws {RangeError} `ERR_INVALID_BUFFER_SIZE` unless the length is a multiple of `width`. */
function swap(buf: Bytes, width: number): Bytes {
	if (buf.length % width !== 0) {
		throw codedError("ERR_INVALID_BUFFER_SIZE", `Buffer size must be a multiple of ${width * 8}-bits`, RangeError);
	}
	for (let at = 0; at < buf.length; at += width) {
		for (let low = at, high = at + width - 1; low < high; low++, high--) {
			const byte = buf[low];
			buf[low] = buf[high];
			buf[high] = byte;
		}
	}
	return buf;
}

/** The accessors, keyed by method name; `this` is the buffer. */
const methods: Record<string, (this: Bytes, ...args: never[]) => unknown> = {
	readUInt8(offset: unknown = 0) { return readUnsigned(this, offset, 1, true); },
	readUInt16LE(offset: unknown = 0) { return readUnsigned(this, offset, 2, true); },
	readUInt16BE(offset: unknown = 0) { return readUnsigned(this, offset, 2, false); },
	readUInt32LE(offset: unknown = 0) { return readUnsigned(this, offset, 4, true); },
	readUInt32BE(offset: unknown = 0) { return readUnsigned(this, offset, 4, false); },
	readUIntLE(offset: unknown, byteLength: unknown) {
		if (offset === undefined) throw invalidArgType("offset", "number", offset);
		return readUnsigned(this, offset, variableWidth(byteLength), true);
	},
	readUIntBE(offset: unknown, byteLength: unknown) {
		if (offset === undefined) throw invalidArgType("offset", "number", offset);
		return readUnsigned(this, offset, variableWidth(byteLength), false);
	},
	readInt8(offset: unknown = 0) { return readSigned(this, offset, 1, true); },
	readInt16LE(offset: unknown = 0) { return readSigned(this, offset, 2, true); },
	readInt16BE(offset: unknown = 0) { return readSigned(this, offset, 2, false); },
	readInt32LE(offset: unknown = 0) { return readSigned(this, offset, 4, true); },
	readInt32BE(offset: unknown = 0) { return readSigned(this, offset, 4, false); },
	readIntLE(offset: unknown, byteLength: unknown) {
		if (offset === undefined) throw invalidArgType("offset", "number", offset);
		return readSigned(this, offset, variableWidth(byteLength), true);
	},
	readIntBE(offset: unknown, byteLength: unknown) {
		if (offset === undefined) throw invalidArgType("offset", "number", offset);
		return readSigned(this, offset, variableWidth(byteLength), false);
	},
	readBigUInt64LE(offset: unknown = 0) { return readBig(this, offset, true); },
	readBigUInt64BE(offset: unknown = 0) { return readBig(this, offset, false); },
	readBigInt64LE(offset: unknown = 0) { return BigInt.asIntN(64, readBig(this, offset, true)); },
	readBigInt64BE(offset: unknown = 0) { return BigInt.asIntN(64, readBig(this, offset, false)); },
	readFloatLE(offset: unknown = 0) { return readFloating(this, offset, float32Bytes, float32, true); },
	readFloatBE(offset: unknown = 0) { return readFloating(this, offset, float32Bytes, float32, false); },
	readDoubleLE(offset: unknown = 0) { return readFloating(this, offset, float64Bytes, float64, true); },
	readDoubleBE(offset: unknown = 0) { return readFloating(this, offset, float64Bytes, float64, false); },

	writeUInt8(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 1, true, 0, 0xff); },
	writeUInt16LE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 2, true, 0, 0xffff); },
	writeUInt16BE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 2, false, 0, 0xffff); },
	writeUInt32LE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 4, true, 0, 0xffffffff); },
	writeUInt32BE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 4, false, 0, 0xffffffff); },
	writeUIntLE(value: unknown, offset: unknown, byteLength: unknown) {
		const width = variableWidth(byteLength);
		return writeInteger(this, value, offset, width, true, 0, 2 ** (8 * width) - 1);
	},
	writeUIntBE(value: unknown, offset: unknown, byteLength: unknown) {
		const width = variableWidth(byteLength);
		return writeInteger(this, value, offset, width, false, 0, 2 ** (8 * width) - 1);
	},
	writeInt8(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 1, true, -0x80, 0x7f); },
	writeInt16LE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 2, true, -0x8000, 0x7fff); },
	writeInt16BE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 2, false, -0x8000, 0x7fff); },
	writeInt32LE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 4, true, -0x80000000, 0x7fffffff); },
	writeInt32BE(value: unknown, offset: unknown = 0) { return writeInteger(this, value, offset, 4, false, -0x80000000, 0x7fffffff); },
	writeIntLE(value: unknown, offset: unknown, byteLength: unknown) {
		const width = variableWidth(byteLength);
		return writeInteger(this, value, offset, width, true, -(2 ** (8 * width - 1)), 2 ** (8 * width - 1) - 1);
	},
	writeIntBE(value: unknown, offset: unknown, byteLength: unknown) {
		const width = variableWidth(byteLength);
		return writeInteger(this, value, offset, width, false, -(2 ** (8 * width - 1)), 2 ** (8 * width - 1) - 1);
	},
	writeBigUInt64LE(value: bigint, offset: unknown = 0) { return writeBig(this, value, offset, true, 0n, 0xffffffffffffffffn); },
	writeBigUInt64BE(value: bigint, offset: unknown = 0) { return writeBig(this, value, offset, false, 0n, 0xffffffffffffffffn); },
	writeBigInt64LE(value: bigint, offset: unknown = 0) { return writeBig(this, value, offset, true, -0x8000000000000000n, 0x7fffffffffffffffn); },
	writeBigInt64BE(value: bigint, offset: unknown = 0) { return writeBig(this, value, offset, false, -0x8000000000000000n, 0x7fffffffffffffffn); },
	writeFloatLE(value: unknown, offset: unknown = 0) { return writeFloating(this, value, offset, float32Bytes, float32, true); },
	writeFloatBE(value: unknown, offset: unknown = 0) { return writeFloating(this, value, offset, float32Bytes, float32, false); },
	writeDoubleLE(value: unknown, offset: unknown = 0) { return writeFloating(this, value, offset, float64Bytes, float64, true); },
	writeDoubleBE(value: unknown, offset: unknown = 0) { return writeFloating(this, value, offset, float64Bytes, float64, false); },

	swap16() { return swap(this, 2); },
	swap32() { return swap(this, 4); },
	swap64() { return swap(this, 8); },
};

/** Adds the accessors to `proto` (`Buffer.prototype`) as Node does: plain enumerable methods,
 * each `UInt` one also under its `Uint` alias. */
export function addNumericMethods(proto: object): void {
	for (const name in methods) {
		const method = methods[name];
		ObjectDefineProperty(proto, name, { value: method, writable: true, enumerable: true, configurable: true });
		if (StringPrototypeIncludes(name, "UInt")) {
			ObjectDefineProperty(proto, StringPrototypeReplace(name, "UInt", "Uint"), { value: method, writable: true, enumerable: true, configurable: true });
		}
	}
}
