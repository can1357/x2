// Node Buffer: byte storage and Python buffer exports come from Uint8Array.
import * as codec from "internal:buffer";
import { Blob } from "internal:blob";
import { codedError } from "internal:errors";
import { addNumericMethods } from "internal:buffer-numbers";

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

export class Buffer extends Uint8Array {
    constructor(value: unknown = 0, offset?: number, length?: number) {
        super(value, offset, length);
    }

    static from(value: unknown, offsetOrEncoding?: number | string, length?: number): Buffer {
        if (typeof value === "string") {
            const bytes = encode(value, encoding(typeof offsetOrEncoding === "string" ? offsetOrEncoding : undefined));
            return new Buffer(bytes.buffer, bytes.byteOffset, bytes.length);
        }
        if (value === null || value === undefined || typeof value === "number" || typeof value === "boolean") {
            throw codedError("ERR_INVALID_ARG_TYPE", "Expected a string, ArrayBuffer or byte sequence", TypeError);
        }
        return new Buffer(value, typeof offsetOrEncoding === "number" ? offsetOrEncoding : undefined, length);
    }

    static alloc(size: number, fill?: number | string | Uint8Array, enc?: string): Buffer {
        const buffer = new Buffer(allocationSize(size));
        if (fill === undefined) return buffer;
        if (typeof fill === "number") {
            buffer.fill(fill);
        } else {
            const pattern = typeof fill === "string" ? encode(fill, encoding(enc)) : fill;
            if (pattern.length !== 0) codec.fillPattern(buffer, pattern);
        }
        return buffer;
    }

    // Uninitialised storage is never exposed across the Python buffer boundary.
    static allocUnsafe(size: number): Buffer {
        return new Buffer(allocationSize(size));
    }

    static allocUnsafeSlow(size: number): Buffer {
        return Buffer.allocUnsafe(size);
    }

    static isBuffer(value: unknown): boolean {
        return value instanceof Buffer;
    }

    static isEncoding(value: unknown): boolean {
        if (typeof value !== "string" || value === "") return false;
        try { encoding(value); return true; } catch { return false; }
    }

    static byteLength(value: unknown, enc?: string): number {
        if (value instanceof ArrayBuffer || ArrayBuffer.isView(value)) return value.byteLength;
        if (typeof value !== "string") throw new TypeError("Expected a string or buffer");
        let resolved;
        try { resolved = encoding(enc); } catch { resolved = "utf8"; }
        switch (resolved) {
            case "utf8": return codec.utf8ByteLength(value);
            case "utf16le": return value.length * 2;
            case "latin1": case "ascii": return value.length;
            case "hex": return value.length >>> 1;
            default: return encode(value, resolved).length;
        }
    }

    static compare(a: Uint8Array, b: Uint8Array): number {
        return codec.compare(a, b);
    }

    static concat(buffers: Uint8Array[], totalLength?: number): Buffer {
        const size = totalLength === undefined
            ? buffers.reduce((n, bytes) => n + bytes.length, 0)
            : allocationSize(totalLength);
        const result = new Buffer(size);
        let offset = 0;
        for (const bytes of buffers) {
            offset += codec.copyBytes(result, offset, bytes);
            if (offset === size) break;
        }
        return result;
    }

    toString(enc?: string, start = 0, end = this.length): string {
        switch (encoding(enc)) {
            case "utf8": return codec.decodeUtf8(this, start, end);
            case "utf16le": return codec.decodeUtf16le(this, start, end);
            case "latin1": return codec.decodeLatin1(this, start, end);
            case "ascii": return codec.decodeAscii(this, start, end);
            case "hex": return codec.encodeHex(this, start, end);
            case "base64": return codec.encodeBase64(this, start, end);
            case "base64url": return codec.encodeBase64(this, start, end, true);
        }
    }

    toLocaleString(): string { return this.toString(); }
    toJSON(): { type: string; data: number[] } { return { type: "Buffer", data: Array.from(this) }; }
    equals(other: Uint8Array): boolean { return codec.compare(this, other) === 0; }
    compare(other: Uint8Array): number { return codec.compare(this, other); }
    slice(start = 0, end = this.length): Buffer { return this.subarray(start, end); }
    copy(target: Uint8Array, targetStart = 0, start = 0, end = this.length): number {
        return codec.copyBytes(target, targetStart, this, start, end);
    }

    write(text: string, offsetOrEncoding: number | string = 0, lengthOrEncoding?: number | string, enc?: string): number {
        if (typeof text !== "string") throw new TypeError("Expected a string");
        const offset = typeof offsetOrEncoding === "number" ? offsetOrEncoding : 0;
        const selected = typeof offsetOrEncoding === "string" ? offsetOrEncoding
            : typeof lengthOrEncoding === "string" ? lengthOrEncoding : enc;
        const available = this.length - offset;
        const length = typeof lengthOrEncoding === "number" ? Math.min(lengthOrEncoding, available) : available;
        if (!Number.isInteger(offset) || offset < 0 || offset > this.length || !Number.isInteger(length) || length < 0) {
            throw new RangeError("Invalid buffer write range");
        }
        const resolved = encoding(selected);
        if (resolved === "utf8") {
            return codec.encodeUtf8Into(text, this.subarray(offset, offset + length))[1];
        }
        const bytes = encode(text, resolved);
        const capacity = resolved === "utf16le" ? length - (length % 2) : length;
        return codec.copyBytes(this, offset, bytes, 0, capacity);
    }
}

addNumericMethods(Buffer.prototype);

/** How many bytes the inspection of a `Buffer` shows. */
export const INSPECT_MAX_BYTES = 50;

// `<Buffer 68 69>`: how Bun's console and `util.inspect` print a Buffer (`inspect.custom`),
// its bytes in hex, then its own named properties.
Object.defineProperty(Buffer.prototype, Symbol.for("nodejs.util.inspect.custom"), {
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
