import { decodeZlib, encodeZlib, runZstdAsync, runZstdSync } from "internal:bun-compression";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { ObjectCreate } from "internal:primordials";

type Input = string | ArrayBufferLike | ArrayBufferView;
const compressionOptions = "ZlibCompressionOptions";
const decompressionOptions = "ZlibDecompressionOptions";
const stringValue = String.prototype.valueOf;
const defaultOptions: object = ObjectCreate(null);

function invalid(message: string): Error {
	return codedError("ERR_INVALID_ARG_TYPE", message, TypeError);
}

function bytes(data: unknown): Input {
	if (typeof data === "string" || ArrayBuffer.isView(data) || data instanceof ArrayBuffer || data instanceof SharedArrayBuffer) return data;
	if (data instanceof String) return stringValue.call(data);
	throw invalid("data must be a string, ArrayBuffer or ArrayBufferView");
}

function dictionary(options: unknown, name: string): object {
	if (options !== null && (typeof options === "object" || typeof options === "function")) return options;
	throw invalid(`${name} must be an object`);
}

function numberOption(options: object, name: string, fallback: number): number {
	const value: unknown = Reflect.get(options, name);
	if (typeof value === "symbol") throw new TypeError("Cannot convert a symbol to a number");
	return value === undefined ? fallback : Number(value);
}

// The native options are loosely converted to f64, then cast to a Rust i32.
function int32(value: number): number {
	return Number.isNaN(value) ? 0 : Math.trunc(Math.max(-2147483648, Math.min(2147483647, value)));
}

function integerOption(options: object, name: string, min: number, max: number, fallback: number): number {
	const value: unknown = Reflect.get(options, name);
	if (value === undefined) return fallback;
	const property = `${compressionOptions}.${name}`;
	if (typeof value !== "number") throw invalidArgType(property, "number", value);
	if (!Number.isInteger(value)) throw outOfRange(property, "an integer", value);
	if (value < min || value > max) throw outOfRange(property, `>= ${min} && <= ${max}`, value);
	return value;
}

function libraryOption(options: object, name: string): string | undefined {
	const library: unknown = Reflect.get(options, "library");
	if (library === null || library === undefined) return undefined;
	if (typeof library === "string") return library;
	if (library instanceof String) return stringValue.call(library);
	throw invalid(`${name}.library must be a string`);
}

function useLibdeflate(library: string | undefined): boolean {
	if (library === "libdeflate") return true;
	if (library === undefined || library === "" || library === "zlib") return false;
	throw invalid("Expected library to be one of 'zlib' or 'libdeflate'");
}

function zlibResult(output: Uint8Array | string): Uint8Array {
	if (typeof output === "string") {
		if (output.startsWith("Cannot create a Buffer larger than ")) throw codedError("ERR_BUFFER_TOO_LARGE", output);
		throw new Error(output);
	}
	return output;
}

function compressZlib(data: unknown, options: unknown, gzip: boolean): Uint8Array {
	const input = bytes(data);
	const opts = dictionary(options, compressionOptions);
	numberOption(opts, "windowBits", 15);
	const library = libraryOption(opts, compressionOptions);
	const level = int32(numberOption(opts, "level", 6));
	const memLevel = integerOption(opts, "memLevel", 1, 9, 8);
	const strategy = integerOption(opts, "strategy", 0, 4, 0);
	const libdeflate = useLibdeflate(library);
	if (libdeflate && (level < 0 || level > 12)) throw invalid("Compression level must be between 0 and 12 for libdeflate");
	return zlibResult(encodeZlib(input, gzip, libdeflate, level, memLevel, strategy));
}

function decompressZlib(data: unknown, options: unknown, gzip: boolean): Uint8Array {
	const input = bytes(data);
	const opts = dictionary(options, decompressionOptions);
	const bits = int32(numberOption(opts, "windowBits", gzip ? 31 : -15));
	numberOption(opts, "level", 0);
	numberOption(opts, "memLevel", 0);
	numberOption(opts, "strategy", 0);
	const libdeflate = useLibdeflate(libraryOption(opts, decompressionOptions));
	return zlibResult(decodeZlib(input, gzip, libdeflate, bits));
}

/** Compresses to gzip format. */
export function gzipSync(data: unknown, options: unknown = defaultOptions): Uint8Array {
	return compressZlib(data, options, true);
}

/** Decompresses gzip input. */
export function gunzipSync(data: unknown, options: unknown = defaultOptions): Uint8Array {
	return decompressZlib(data, options, true);
}

/** Compresses to raw DEFLATE format. */
export function deflateSync(data: unknown, options: unknown = defaultOptions): Uint8Array {
	return compressZlib(data, options, false);
}

/** Decompresses raw DEFLATE input. */
export function inflateSync(data: unknown, options: unknown = defaultOptions): Uint8Array {
	return decompressZlib(data, options, false);
}

function zstdLevel(options: unknown): number {
	const level = int32(numberOption(dictionary(options, "ZstdCompressionOptions"), "level", 3));
	if (level < 1 || level > 22) throw invalid("Compression level must be between 1 and 22");
	return level;
}

function zstdResult(output: Uint8Array | string): Buffer {
	if (typeof output === "string") throw codedError("ERR_ZSTD", output);
	return Buffer.from(output.buffer, output.byteOffset, output.byteLength);
}

/** Compresses to a single Zstandard frame. */
export function zstdCompressSync(data: unknown, options: unknown = defaultOptions): Buffer {
	return zstdResult(runZstdSync(bytes(data), zstdLevel(options)));
}

/** Decompresses every Zstandard frame in the input. */
export function zstdDecompressSync(data: unknown): Buffer {
	return zstdResult(runZstdSync(bytes(data), 0));
}

/** Compresses to Zstandard on the native work pool. Invalid arguments throw synchronously. */
export function zstdCompress(data: unknown, options: unknown = defaultOptions): Promise<Buffer> {
	return runZstdAsync(bytes(data), zstdLevel(options)).then(zstdResult);
}

/** Decompresses Zstandard on the native work pool. Invalid arguments throw synchronously. */
export function zstdDecompress(data: unknown): Promise<Buffer> {
	return runZstdAsync(bytes(data), 0).then(zstdResult);
}
