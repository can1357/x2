// Node Buffer: byte storage and Python buffer exports come from Uint8Array.
import * as codec from "internal:buffer";
import { Blob } from "internal:blob";
import { codedError, invalidArgType, invalidArgValue, outOfRange } from "internal:errors";
import { addNumericMethods } from "internal:buffer-numbers";
import { ObjectDefineProperty, ObjectSetPrototypeOf, SymbolFor } from "internal:primordials";
import { isAnyArrayBuffer, isTypedArray } from "internal:types";
import { validateArray, validateInteger, validateString } from "internal:validators";

/** Node's `kMaxLength`. */
const kMaxLength = 2 ** 53 - 1;

/** Node's `validateOffset`: an integer in `[min, max]`. */
function validateOffset(value: unknown, name: string, min = 0, max = kMaxLength): asserts value is number {
    validateInteger(value, name, min, max);
}

function isUint8Array(value: unknown): value is Uint8Array {
    return value instanceof Uint8Array;
}

function bufferOutOfBounds(name?: string): Error {
    const message = name ? `"${name}" is outside of buffer bounds` : "Attempt to access memory outside buffer bounds";
    return codedError("ERR_BUFFER_OUT_OF_BOUNDS", message, RangeError);
}

type Encoding = "utf8" | "utf16le" | "latin1" | "ascii" | "hex" | "base64" | "base64url";

function encoding(name?: string): Encoding {
    switch (name?.toLowerCase()) {
        case undefined: case "": case "utf8": case "utf-8": return "utf8";
        case "ucs2": case "ucs-2": case "utf16le": case "utf-16le": return "utf16le";
        case "latin1": case "binary": return "latin1";
        case "ascii": return "ascii";
        case "hex": return "hex";
        case "base64": return "base64";
        case "base64url": return "base64url";
        default: throw codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${name}`, TypeError);
    }
}

/** Node's `getEncodingOps`: the encoding a name stands for, case-insensitively; `undefined`
 * for an unknown name (the empty one included). */
function lookupEncoding(name: string): Encoding | undefined {
    if (name === "") return undefined;
    try { return encoding(name); } catch { return undefined; }
}

/** `buf.toString(enc, start, end)` for the arguments `bufferToString` leaves to script:
 * Node's bound arithmetic (with its coercions), then its encoding check. */
function slowToString(buf: Buffer, enc: unknown, start: unknown, end: unknown): string {
    const len = buf.length;
    let from = start as number;
    if (from <= 0) from = 0;
    else if (from >= len) return "";
    else from = Math.trunc(from) || 0;
    let to = end as number;
    if (to === undefined || to > len) to = len;
    else to = Math.trunc(to) || 0;
    if (to <= from) return "";
    if (enc === undefined) return codec.decodeUtf8(buf, from, to);
    const resolved = lookupEncoding(`${enc}`);
    if (resolved === undefined) throw codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${enc}`, TypeError);
    switch (resolved) {
        case "utf8": return codec.decodeUtf8(buf, from, to);
        case "utf16le": return codec.decodeUtf16le(buf, from, to);
        case "latin1": return codec.decodeLatin1(buf, from, to);
        case "ascii": return codec.decodeAscii(buf, from, to);
        case "hex": return codec.encodeHex(buf, from, to);
        case "base64": return codec.encodeBase64(buf, from, to);
        case "base64url": return codec.encodeBase64(buf, from, to, true);
    }
}

/** Node's `IndexOfOffset`: where a search for `needleLength` bytes starts in `length` bytes
 * from `offset` (negative counts from the end); -1 when no position qualifies. */
function searchStart(length: number, offset: number, needleLength: number, forward: boolean): number {
    if (offset < 0) {
        if (offset + length >= 0) return length + offset;
        return forward || needleLength === 0 ? 0 : -1;
    }
    if (offset + needleLength <= length) return offset;
    if (needleLength === 0) return length;
    return forward ? -1 : length - 1;
}

/** Node's `bidirectionalIndexOf`: the first (`forward`) or last position at or after (before)
 * `byteOffset` where `value` occurs in `buf` below `end` (a byte, a string in `enc`, or bytes);
 * -1 if none. A UTF-16 search compares whole units. */
function search(buf: Uint8Array, value: unknown, byteOffset: unknown, end: unknown, enc: unknown, forward: boolean): number {
    if (typeof end === "string") {
        enc = end;
        end = buf.length;
    } else if (end === undefined) {
        end = buf.length;
    }
    if (typeof byteOffset === "string") {
        enc = byteOffset;
        byteOffset = undefined;
    }
    let offset = Math.min(Math.max(+(byteOffset as number), -0x80000000), 0x7fffffff);
    offset = Number.isNaN(offset) ? (forward ? 0 : buf.length) : Math.trunc(offset);
    const endIndex = Math.trunc(+(end as number)) || 0;
    if (typeof value === "number") {
        // Node's `IndexOfNumberImpl`.
        const opt = searchStart(buf.length, offset, 1, forward);
        if (opt <= -1 || buf.length === 0) return -1;
        const searchEnd = Math.min(Math.max(endIndex, 0), buf.length);
        const byte = (value >>> 0) & 0xff;
        if (forward) {
            if (opt >= searchEnd) return -1;
            return Uint8Array.prototype.indexOf.call(buf.subarray(0, searchEnd), byte, opt);
        }
        const backwardEnd = Math.min(opt + 1, searchEnd);
        return backwardEnd === 0 ? -1 : Uint8Array.prototype.lastIndexOf.call(buf, byte, backwardEnd - 1);
    }
    const resolved = enc === undefined ? "utf8" : lookupEncoding(`${enc}`);
    let needle: Uint8Array;
    // Node's `IndexOfString` searches UTF-16 from an even start in an even-length haystack.
    let aligned = false;
    if (typeof value === "string") {
        if (resolved === undefined) throw codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${enc}`, TypeError);
        needle = encode(value, resolved);
        aligned = resolved === "utf16le";
    } else if (value instanceof Uint8Array) {
        needle = value;
    } else {
        throw invalidArgType("value", ["number", "string", "Buffer", "Uint8Array"], value);
    }
    const utf16 = resolved === "utf16le";
    // Node's `GetIndexOfSearchRange`.
    const length = aligned ? buf.length & ~1 : buf.length;
    let searchEnd = Math.min(Math.max(endIndex, 0), length);
    if (utf16) searchEnd &= ~1;
    let start = searchStart(length, offset, needle.length, forward);
    if (needle.length === 0) return Math.min(start, searchEnd);
    if (length === 0 || start <= -1) return -1;
    if (start >= searchEnd) {
        if (forward || searchEnd === 0) return -1;
        start = searchEnd - 1;
    }
    if (aligned && forward) {
        start += start % 2;
        if (start >= searchEnd) return -1;
    }
    if ((forward && needle.length + start > searchEnd) || needle.length > searchEnd) return -1;
    const hay = buf.subarray(0, searchEnd);
    if (!utf16) return forward ? codec.indexOf(hay, needle, start) : codec.lastIndexOf(hay, needle, start);
    if (searchEnd < 2 || needle.length < 2) return -1;
    // Whole units: the needle's odd byte is dropped, matches sit at even offsets.
    needle = needle.subarray(0, needle.length & ~1);
    start &= ~1;
    for (;;) {
        const found = forward ? codec.indexOf(hay, needle, start) : codec.lastIndexOf(hay, needle, start);
        if (found === -1 || found % 2 === 0) return found;
        start = forward ? found + 1 : found - 1;
        if (start < 0) return -1;
    }
}

function encode(text: string, enc: Encoding): Uint8Array {
    switch (enc) {
        case "utf8": return codec.encodeUtf8(text);
        case "utf16le": return codec.encodeUtf16le(text);
        case "latin1": case "ascii": return codec.encodeLatin1(text);
        case "hex": return codec.decodeHex(text);
        case "base64": case "base64url": return codec.decodeBase64(text);
    }
}

function allocationSize(size: number): number {
    if (typeof size !== "number") {
        throw codedError("ERR_INVALID_ARG_TYPE", 'The "size" argument must be a number', TypeError);
    }
    if (!Number.isFinite(size) || size < 0 || size > Number.MAX_SAFE_INTEGER) {
        throw codedError("ERR_OUT_OF_RANGE", `Invalid buffer size: ${size}`, RangeError);
    }
    return Math.trunc(size);
}

/** Node's internal `FastBuffer`: the `Uint8Array` subclass every `Buffer` is an instance of.
 * `Buffer.prototype` is its prototype, and its `constructor` is `Buffer`. */
class FastBuffer extends Uint8Array {
    // The VM constructs this exact forwarding class as a native Uint8Array. Subclasses
    // still execute this constructor through super(), including when the library is overridden.
    constructor(value: unknown = 0, offset?: number, length?: number) {
        super(value, offset, length);
    }

    toString(enc?: string, start?: number, end?: number): string {
        const text = codec.bufferToString(this, enc, start, end);
        return text !== undefined ? text : slowToString(this, enc, start, end);
    }

    toLocaleString(): string { return this.toString(); }

    toJSON(): { type: string; data: number[] } {
        const data = new Array<number>(this.length);
        for (let i = 0; i < this.length; i++) data[i] = this[i];
        return { type: "Buffer", data };
    }

    equals(otherBuffer: unknown): boolean {
        if (!isUint8Array(otherBuffer)) throw invalidArgType("otherBuffer", ["Buffer", "Uint8Array"], otherBuffer);
        if (this === otherBuffer) return true;
        const len = this.byteLength;
        if (len !== otherBuffer.byteLength) return false;
        return len === 0 || codec.compare(this, otherBuffer) === 0;
    }

    compare(target: unknown, targetStart?: unknown, targetEnd?: unknown, sourceStart?: unknown, sourceEnd?: unknown): number {
        if (!isUint8Array(target)) throw invalidArgType("target", ["Buffer", "Uint8Array"], target);
        if (arguments.length === 1) return codec.compare(this, target);
        if (targetStart === undefined) targetStart = 0;
        else validateOffset(targetStart, "targetStart");
        if (targetEnd === undefined) targetEnd = target.length;
        else validateOffset(targetEnd, "targetEnd", 0, target.length);
        if (sourceStart === undefined) sourceStart = 0;
        else validateOffset(sourceStart, "sourceStart");
        if (sourceEnd === undefined) sourceEnd = this.length;
        else validateOffset(sourceEnd, "sourceEnd", 0, this.length);
        const [ts, te, ss, se] = [targetStart, targetEnd, sourceStart, sourceEnd] as number[];
        if (ss >= se) return ts >= te ? 0 : -1;
        if (ts >= te) return 1;
        // Node's native `compareOffset` checks the starts against the lengths.
        if (ss > this.length) throw codedError("ERR_OUT_OF_RANGE", 'The value of "sourceStart" is out of range.', RangeError);
        if (ts > target.length) throw codedError("ERR_OUT_OF_RANGE", 'The value of "targetStart" is out of range.', RangeError);
        return codec.compare(this.subarray(ss, se), target.subarray(ts, te));
    }

    slice(start = 0, end = this.length): Buffer { return this.subarray(start, end); }

    indexOf(value: unknown, byteOffset?: unknown, end?: unknown, enc?: unknown): number {
        return search(this, value, byteOffset, end, enc, true);
    }

    lastIndexOf(value: unknown, byteOffset?: unknown, end?: unknown, enc?: unknown): number {
        return search(this, value, byteOffset, end, enc, false);
    }

    includes(value: unknown, byteOffset?: unknown, end?: unknown, enc?: unknown): boolean {
        return search(this, value, byteOffset, end, enc, true) !== -1;
    }

    fill(value: unknown, offset?: unknown, end?: unknown, enc?: unknown): this {
        let selected: Encoding | undefined;
        if (typeof value === "string") {
            if (offset === undefined || typeof offset === "string") {
                enc = offset;
                offset = 0;
                end = this.length;
            } else if (typeof end === "string") {
                enc = end;
                end = this.length;
            }
            selected = enc === undefined || enc === null || enc === "" ? "utf8" : lookupEncoding(`${enc}`);
            if (selected === undefined) {
                validateString(enc, "encoding");
                throw codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${enc}`, TypeError);
            }
            if (value.length === 0) {
                value = 0;
            } else if (value.length === 1) {
                const code = value.charCodeAt(0);
                if ((selected === "utf8" || selected === "ascii") && code < 128) value = code;
                else if (selected === "latin1") value = code;
            }
        }
        if (offset === undefined) {
            offset = 0;
            end = this.length;
        } else {
            validateOffset(offset, "offset");
            if (end === undefined) end = this.length;
            else validateOffset(end, "end", 0, this.length);
            if ((offset as number) >= (end as number)) return this;
        }
        const [from, to] = [offset as number, end as number];
        if (typeof value === "number") {
            if (from > to || to > this.byteLength) throw bufferOutOfBounds();
            Uint8Array.prototype.fill.call(this, value, from, to);
            return this;
        }
        // Node's native `fill`: a view repeats its bytes, any other non-string value is a byte.
        let pattern: Uint8Array;
        if (ArrayBuffer.isView(value)) {
            pattern = new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
        } else if (typeof value === "string") {
            pattern = encode(value, selected ?? "utf8");
        } else {
            Uint8Array.prototype.fill.call(this, (+(value as number) >>> 0) & 255, from, to);
            return this;
        }
        if (pattern.length === 0) throw invalidArgValue("value", value);
        codec.fillPattern(this, pattern, from, to);
        return this;
    }

    copy(target: unknown, targetStart?: unknown, sourceStart?: unknown, sourceEnd?: unknown): number {
        if (!ArrayBuffer.isView(this)) throw invalidArgType("source", ["Buffer", "Uint8Array"], this);
        if (!ArrayBuffer.isView(target)) throw invalidArgType("target", ["Buffer", "Uint8Array"], target);
        const toInteger = (n: unknown, fallback: number): number => {
            const number = +(n as number);
            if (!Number.isNaN(number) && number >= Number.MIN_SAFE_INTEGER && number <= Number.MAX_SAFE_INTEGER) {
                return number % 1 === 0 ? number : Math.floor(number);
            }
            return fallback;
        };
        let ts = 0;
        if (targetStart !== undefined) {
            ts = Number.isInteger(targetStart) ? targetStart as number : toInteger(targetStart, 0);
            if (ts < 0) throw outOfRange("targetStart", ">= 0", ts);
        }
        const sourceLength = this.byteLength;
        let ss = 0;
        if (sourceStart !== undefined) {
            ss = Number.isInteger(sourceStart) ? sourceStart as number : toInteger(sourceStart, 0);
            if (ss < 0 || ss > sourceLength) throw outOfRange("sourceStart", `>= 0 && <= ${sourceLength}`, ss);
        }
        let se = sourceLength;
        if (sourceEnd !== undefined) {
            se = Number.isInteger(sourceEnd) ? sourceEnd as number : toInteger(sourceEnd, 0);
            if (se < 0) throw outOfRange("sourceEnd", ">= 0", se);
        }
        const targetLength = target.byteLength;
        if (ts >= targetLength || ss >= se) return 0;
        if (se - ss > targetLength - ts) se = ss + targetLength - ts;
        let count = se - ss;
        if (count > sourceLength - ss) count = sourceLength - ss;
        if (count <= 0) return 0;
        const into = new Uint8Array(target.buffer, target.byteOffset, targetLength);
        return codec.copyBytes(into, ts, this, ss, ss + count);
    }

    write(text: unknown, offset?: unknown, length?: unknown, enc?: unknown): number {
        const len = this.length;
        if (offset === undefined) return writeEncoded(this, text, 0, len, "utf8");
        if (length === undefined && typeof offset === "string") {
            enc = offset;
            length = len;
            offset = 0;
        } else {
            validateOffset(offset, "offset", 0, len);
            const remaining = len - offset;
            if (length === undefined) {
                length = remaining;
            } else if (typeof length === "string") {
                enc = length;
                length = remaining;
            } else {
                validateOffset(length, "length", 0, len);
                if (length > remaining) length = remaining;
            }
        }
        const [from, count] = [offset as number, length as number];
        if (!enc || enc === "utf8") return writeEncoded(this, text, from, count, "utf8");
        if (enc === "ascii") return writeEncoded(this, text, from, count, "latin1");
        const resolved = lookupEncoding(`${enc}`);
        if (resolved === undefined) throw codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${enc}`, TypeError);
        return writeEncoded(this, text, from, count, resolved);
    }
}

/** Node's `<encoding>Write(buf, string, offset, length)`: the bytes of `text` that fit in
 * `length` bytes at `offset` (whole UTF-8 characters, whole UCS-2 units). */
function writeEncoded(buf: Uint8Array, text: unknown, offset: number, length: number, enc: Encoding): number {
    if (typeof text !== "string") throw codedError("ERR_INVALID_ARG_TYPE", "argument must be a string", TypeError);
    if (enc === "utf8") return codec.encodeUtf8Into(text, buf.subarray(offset, offset + length))[1];
    const bytes = encode(text, enc);
    const capacity = enc === "utf16le" ? length - (length % 2) : length;
    return codec.copyBytes(buf, offset, bytes, 0, capacity);
}

/** Node's `Buffer(arg, encodingOrOffset, length)`, with or without `new`: `Buffer.alloc` of a
 * Number, else `Buffer.from`. Every buffer is a `FastBuffer`, which shares its prototype. */
export function Buffer(arg: unknown, encodingOrOffset?: unknown, length?: number): FastBuffer {
    if (typeof arg === "number") {
        if (typeof encodingOrOffset === "string") throw invalidArgType("string", "string", arg);
        return Buffer.alloc(arg);
    }
    return Buffer.from(arg, encodingOrOffset as number | string | undefined, length);
}

/** A `Buffer` is a `FastBuffer`. */
export type Buffer = FastBuffer;

ObjectDefineProperty(FastBuffer.prototype, "constructor", { value: Buffer, writable: true, enumerable: false, configurable: true });
Buffer.prototype = FastBuffer.prototype;
ObjectSetPrototypeOf(Buffer, Uint8Array);
ObjectDefineProperty(Buffer, Symbol.species, { get: () => FastBuffer, enumerable: false, configurable: true });

/** Node's pool size: `Buffer.allocUnsafe`, `Buffer.from` of strings, array-likes and views,
 * `Buffer.copyBytesFrom` and `Buffer.concat` cut buffers of fewer than half of it from a
 * shared pool of this many bytes (read when a pool is made), as node 26 does. */
Buffer.poolSize = 64 * 1024;

/** Node's `fromString`: the bytes of `value` in an encoding (UTF-8 unless a non-empty string
 * names another), from the pool when short. */
function fromString(value: string, encodingName: unknown): FastBuffer {
    const made = codec.bufferFromString(value, encodingName);
    if (made !== undefined) return made;
    // Reached for an unknown encoding (which throws) or a `Buffer.poolSize` the pool cannot
    // use: a buffer of its own, as node's `createFromString` makes.
    const enc = typeof encodingName === "string" && encodingName !== "" ? encoding(encodingName) : "utf8";
    if (enc === "utf8") return codec.encodeUtf8Buffer(value, FastBuffer);
    const bytes = encode(value, enc);
    return new FastBuffer(bytes.buffer, bytes.byteOffset, bytes.length);
}

/** Node's `fromArrayBuffer`: a view of `buffer` from `byteOffset` (NaN or absent: 0) for
 * `length` bytes (absent: the rest; not positive: none). */
function fromArrayBuffer(buffer: ArrayBuffer, byteOffset: unknown, length: unknown): FastBuffer {
    let offset = byteOffset === undefined ? 0 : +(byteOffset as number);
    if (Number.isNaN(offset)) offset = 0;
    const maxLength = buffer.byteLength - offset;
    if (maxLength < 0) throw bufferOutOfBounds("offset");
    let size: number | undefined;
    if (length !== undefined) {
        size = +(length as number);
        if (size > 0) {
            if (size > maxLength) throw bufferOutOfBounds("length");
        } else {
            size = 0;
        }
    }
    return new FastBuffer(buffer, offset, size);
}

/** Node's `fromArrayLike`: a copy of the elements of `items`, from the pool when short. */
function fromArrayLike(items: ArrayLike<number>): FastBuffer {
    const length = items.length;
    if (length <= 0) return new FastBuffer();
    if (length < (Buffer.poolSize >>> 1)) {
        const pooled = codec.bufferPooled(Math.trunc(length));
        if (pooled !== undefined) {
            pooled.set(items, 0);
            return pooled;
        }
    }
    return new FastBuffer(items);
}

/** Node's `fromObject`: an array-like or view copied, or the `data` of a `toJSON()` result;
 * `undefined` for other objects. */
function fromObject(value: object): FastBuffer | undefined {
    const object = value as { length?: unknown; buffer?: unknown; type?: unknown; data?: unknown };
    if (object.length !== undefined || isAnyArrayBuffer(object.buffer)) {
        if (typeof object.length !== "number") return new FastBuffer();
        return fromArrayLike(value as ArrayLike<number>);
    }
    if (object.type === "Buffer" && Array.isArray(object.data)) return fromArrayLike(object.data as number[]);
    return undefined;
}

/** Node's `Buffer.from(value, encodingOrOffset, length)`: a string encoded, a view of an
 * `ArrayBuffer`, or a copy of an array-like, view or `toJSON()` result (after `valueOf` or
 * `Symbol.toPrimitive` of other objects); the copies come from the pool when short. */
Buffer.from = function from(value: unknown, encodingOrOffset?: unknown, length?: unknown): FastBuffer {
    if (typeof value === "string") return fromString(value, encodingOrOffset);
    // A Python buffer exporter (`bytes`, `bytearray`, `memoryview`) is a byte sequence,
    // copied before any of its attributes is read as a JS property.
    const exported = codec.bufferFromExport(value);
    if (exported !== undefined) return exported;
    if (typeof value === "object" && value !== null) {
        if (isAnyArrayBuffer(value)) return fromArrayBuffer(value as ArrayBuffer, encodingOrOffset, length);
        const object = value as { valueOf?: () => unknown; [Symbol.toPrimitive]?: unknown };
        const valueOf = object.valueOf && object.valueOf();
        if (valueOf != null && valueOf !== value && (typeof valueOf === "string" || typeof valueOf === "object")) {
            return from(valueOf, encodingOrOffset, length);
        }
        const made = fromObject(value);
        if (made !== undefined) return made;
        const toPrimitive = object[Symbol.toPrimitive];
        if (typeof toPrimitive === "function") {
            const primitive: unknown = toPrimitive.call(value, "string");
            if (typeof primitive === "string") return fromString(primitive, encodingOrOffset);
        }
    }
    throw invalidArgType("first argument", ["string", "Buffer", "ArrayBuffer", "Array", "Array-like Object"], value);
};

/** Node's `Buffer.copyBytesFrom(view, offset, length)`: a copy of the bytes of `length`
 * elements of the typed array `view` from element `offset`, from the pool when short. */
Buffer.copyBytesFrom = function copyBytesFrom(view: unknown, offset?: unknown, length?: unknown): FastBuffer {
    if (!isTypedArray(view)) throw invalidArgType("view", ["TypedArray"], view);
    const typed = view as Uint8Array;
    const viewLength = typed.length;
    if (viewLength === 0) return new FastBuffer();
    let start = 0;
    let end = viewLength;
    if (offset !== undefined) {
        validateInteger(offset, "offset", 0);
        if ((offset as number) >= viewLength) return new FastBuffer();
        start = offset as number;
    }
    if (length !== undefined) {
        validateInteger(length, "length", 0);
        end = Math.min(start + (length as number), viewLength);
    }
    if (end <= start) return new FastBuffer();
    const elementSize = typed.byteLength / viewLength;
    return fromArrayLike(new Uint8Array(typed.buffer, typed.byteOffset + start * elementSize, (end - start) * elementSize));
};

/** Node's `kMaxAlignment`: the largest alignment `allocUnsafe` and `allocUnsafeSlow` accept. */
const kMaxAlignment = 2 ** 30;
/** Node's `kPoolAlignment`: pooled buffers can be aligned up to this. */
const kPoolAlignment = 64;

/** Node's `allocate(size)`: `size` bytes, from the pool when short. */
function allocate(size: number): FastBuffer {
    if (size <= 0) return new FastBuffer();
    if (size < (Buffer.poolSize >>> 1)) {
        const pooled = codec.bufferPooled(size);
        if (pooled !== undefined) return pooled;
    }
    return new FastBuffer(size);
}

/** Node's `allocateAligned(size, alignment)`: `size` bytes at an `alignment`-aligned address,
 * from the pool when short and the alignment is at most the pool's. */
function allocateAligned(size: number, alignment: number): FastBuffer {
    if (size <= 0) return new FastBuffer();
    if (alignment <= kPoolAlignment && size < (Buffer.poolSize >>> 1)) {
        const pooled = codec.bufferPooled(size, alignment);
        if (pooled !== undefined) return pooled;
    }
    return codec.bufferAligned(size, alignment);
}

/** Node's `validateAlignment`: a power of two in `[1, 2 ** 30]` that leaves room for `size`. */
function validateAlignment(size: number, alignment: unknown): asserts alignment is number {
    validateInteger(alignment, "alignment", 1, kMaxAlignment);
    if ((alignment & (alignment - 1)) !== 0) throw invalidArgValue("alignment", alignment, "must be a power of two");
    const padding = Math.max(alignment, 8);
    if (size > kMaxLength - padding) throw outOfRange("size", `<= ${kMaxLength - padding}`, size);
}

Buffer.of = function of(...items: number[]): FastBuffer {
    const result = new FastBuffer(items.length);
    for (let k = 0; k < items.length; k++) result[k] = items[k];
    return result;
};

Buffer.alloc = function alloc(size: number, fill?: number | string | Uint8Array, enc?: string): FastBuffer {
    const buffer = new FastBuffer(typeof size === "number" && size >>> 0 === size ? size : allocationSize(size));
    if (fill === undefined) return buffer;
    if (typeof fill === "number") {
        buffer.fill(fill);
    } else {
        const pattern = typeof fill === "string" ? encode(fill, encoding(enc)) : fill;
        if (pattern.length !== 0) codec.fillPattern(buffer, pattern);
    }
    return buffer;
};

// Pools are zeroed when made; a pooled buffer holds what earlier users of its bytes wrote
// there through the pool, as node's do.
Buffer.allocUnsafe = function allocUnsafe(size: number, alignment?: number): FastBuffer {
    const length = allocationSize(size);
    if (alignment === undefined) return allocate(length);
    validateAlignment(length, alignment);
    return allocateAligned(length, alignment);
};

Buffer.allocUnsafeSlow = function allocUnsafeSlow(size: number, alignment?: number): FastBuffer {
    const length = allocationSize(size);
    if (alignment === undefined) return new FastBuffer(length);
    validateAlignment(length, alignment);
    return codec.bufferAligned(length, alignment);
};

Buffer.isBuffer = function isBuffer(value: unknown): boolean {
    return value instanceof Buffer;
};

Buffer.compare = function compare(buf1: unknown, buf2: unknown): number {
    if (!isUint8Array(buf1)) throw invalidArgType("buf1", ["Buffer", "Uint8Array"], buf1);
    if (!isUint8Array(buf2)) throw invalidArgType("buf2", ["Buffer", "Uint8Array"], buf2);
    if (buf1 === buf2) return 0;
    return codec.compare(buf1, buf2);
};

Buffer.isEncoding = function isEncoding(value: unknown): boolean {
    if (typeof value !== "string" || value === "") return false;
    try { encoding(value); return true; } catch { return false; }
};

Buffer.concat = function concat(list: unknown, length?: unknown): FastBuffer {
    validateArray(list, "list");
    const items = list as unknown[];
    if (items.length === 0) return new FastBuffer();
    if (length === undefined) {
        let total = 0;
        for (let i = 0; i < items.length; i++) {
            const buf = items[i];
            if (!isUint8Array(buf)) throw invalidArgType(`list[${i}]`, ["Buffer", "Uint8Array"], buf);
            total += buf.byteLength;
        }
        length = total;
    } else {
        validateOffset(length, "length");
        for (let i = 0; i < items.length; i++) {
            if (!isUint8Array(items[i])) throw invalidArgType(`list[${i}]`, ["Buffer", "Uint8Array"], items[i]);
        }
    }
    const size = length as number;
    const result = allocate(size);
    let pos = 0;
    for (const buf of items as Uint8Array[]) {
        pos += codec.copyBytes(result, pos, buf);
        if (pos === size) break;
    }
    // A pooled buffer may hold bytes written through the pool before.
    if (pos < size) result.fill(0, pos, size);
    return result;
};

Buffer.byteLength = function byteLength(value: unknown, enc?: unknown): number {
    if (typeof value !== "string") {
        if (ArrayBuffer.isView(value) || value instanceof ArrayBuffer || value instanceof SharedArrayBuffer) {
            return (value as ArrayBufferView).byteLength;
        }
        throw invalidArgType("string", ["string", "Buffer", "ArrayBuffer"], value);
    }
    const len = value.length;
    if (len === 0) return 0;
    if (!enc || enc === "utf8") return codec.utf8ByteLength(value);
    if (enc === "ascii") return len;
    switch (lookupEncoding(`${enc}`)) {
        case "utf16le": return len * 2;
        case "latin1": case "ascii": return len;
        case "hex": return len >>> 1;
        case "base64": case "base64url": {
            let bytes = len;
            if (value.charCodeAt(bytes - 1) === 0x3d) bytes--;
            if (bytes > 1 && value.charCodeAt(bytes - 1) === 0x3d) bytes--;
            return (bytes * 3) >>> 2;
        }
        default: return codec.utf8ByteLength(value);
    }
};

addNumericMethods(Buffer.prototype);

// The natives of `internal:buffer` answer the common calls in one step and pass any other
// call, unchanged, to the methods above; they become the methods (enumerable, as Node's).
codec.installBufferNatives(Buffer.prototype, Buffer);

/** How many bytes the inspection of a `Buffer` shows. */
export const INSPECT_MAX_BYTES = 50;

// `<Buffer 68 69>`: how Bun's console and `util.inspect` print a Buffer (`inspect.custom`),
// its bytes in hex, then its own named properties.
ObjectDefineProperty(Buffer.prototype, SymbolFor("nodejs.util.inspect.custom"), {
    value: function inspect(this: Buffer, _depth?: unknown, options?: unknown, inspectValue?: unknown): string {
        const shown = Math.min(INSPECT_MAX_BYTES, this.length);
        let text = "";
        for (let i = 0; i < shown; i++) text += `${i === 0 ? "" : " "}${this[i].toString(16).padStart(2, "0")}`;
        const remaining = this.length - INSPECT_MAX_BYTES;
        if (remaining > 0) text += ` ... ${remaining} more byte${remaining > 1 ? "s" : ""}`;
        const format = typeof inspectValue === "function" ? (inspectValue as (value: unknown, options?: unknown) => string) : String;
        for (const key of Object.keys(this)) {
            if (/^(0|[1-9][0-9]*)$/.test(key)) continue;
            text += `, ${key}: ${format((this as unknown as Record<string, unknown>)[key], options)}`;
        }
        return `<${this.constructor.name} ${text}>`;
    },
    writable: true,
    enumerable: false,
    configurable: true,
});

export const SlowBuffer = Buffer.allocUnsafeSlow;
export { Blob };
export default { Blob, Buffer, SlowBuffer, INSPECT_MAX_BYTES };
