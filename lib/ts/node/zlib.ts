// node:zlib — deflate/inflate, raw, gzip/gunzip and unzip (auto-detect) and Brotli as
// Transform streams (`Gzip`, `createGunzip`, …), one-shot and callback APIs, `crc32`,
// `constants` and `codes`, over Python's native `zlib` (`compressobj`/`decompressobj`)
// and libbrotli (`internal:brotli`). Zstandard streams run over the native `_zstd` codec.
// Not here: `Zlib#params` (Python's zlib cannot change a compressor's level) and the `info`
// option.
//
// Ported from Node.js lib/zlib.js; the engine behaviours Node implements in C++
// (src/node_zlib.cc: unzip header detection, concatenated gzip members, error
// messages and codes) are reproduced on top of Python's stream objects.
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

import * as zlibpy from "py:zlib";
import { Buffer } from "node:buffer";
import { Transform, finished } from "node:stream";
import { invalidArgType } from "internal:errors";
import { nextTick } from "internal:loop";
import { validateFunction, validateUint32 } from "internal:validators";
import {
	constants, codes, bytesOf, ZlibEngine, BrotliEngine, ZstdCodec, EMPTY,
	deflateParams, brotliParams, zstdParams, zlibParams, zlibRun,
	type StreamOptions, type Engine,
} from "internal:zlib/codec";
import { ObjectDefineProperty, ObjectEntries, StringPrototypeStartsWith } from "internal:primordials";

export { constants, codes };
const { Z_NO_FLUSH, Z_BLOCK, Z_FULL_FLUSH, DEFLATE, INFLATE, GZIP, GUNZIP, DEFLATERAW, INFLATERAW,
	UNZIP, BROTLI_DECODE, BROTLI_ENCODE, BROTLI_OPERATION_FLUSH } = constants;
// biome-ignore lint/suspicious/noExplicitAny: methods exposed by Node streams
type Dynamic = any;
type Callback = (this: unknown, ...args: unknown[]) => void;

class ZstdTransform extends Transform {
	readonly #codec: ZstdCodec;
	constructor(mode: number, options?: unknown) {
		super(options);
		this.#codec = new ZstdCodec(zstdParams(options, mode));
	}
	_transform(chunk: Buffer, _encoding: string, callback: (error?: unknown) => void): void {
		try { this.#codec.push(chunk, false, bytes => this.push(bytes)); }
		catch (error) { callback(error); return; }
		callback();
	}
	_flush(callback: (error?: unknown) => void): void {
		try { this.#codec.push(EMPTY, true, bytes => this.push(bytes)); }
		catch (error) { callback(error); return; }
		callback();
	}
}

/** Incremental Zstandard frame compressor. */
export class ZstdCompress extends ZstdTransform {
	constructor(options?: unknown) { super(constants.ZSTD_COMPRESS, options); }
}
/** Incremental Zstandard frame decompressor, including concatenated frames. */
export class ZstdDecompress extends ZstdTransform {
	constructor(options?: unknown) { super(constants.ZSTD_DECOMPRESS, options); }
}

export function createZstdCompress(options?: unknown): ZstdCompress { return new ZstdCompress(options); }
export function createZstdDecompress(options?: unknown): ZstdDecompress { return new ZstdDecompress(options); }

/** Marks the zero-length chunks `flush()` writes with their flush kind. */
const kFlushFlag = Symbol("kFlushFlag");
/** One zero-length chunk per flush kind (Node's kFlushBuffers). */
const kFlushBuffers: Buffer[] = [];
for (let kind = Z_NO_FLUSH; kind <= Z_BLOCK; kind++) {
	const chunk: Dynamic = Buffer.alloc(0);
	chunk[kFlushFlag] = kind;
	kFlushBuffers[kind] = chunk;
}

/** Rank of each flush kind (by value), from Z_NO_FLUSH up through Z_BLOCK, Z_PARTIAL_FLUSH, Z_SYNC_FLUSH, Z_FULL_FLUSH, Z_FINISH. */
const FLUSHINESS = [0, 2, 3, 4, 5, 1];

/**
 * Node's ZlibBase: each written chunk goes through the engine under the default flush kind
 * (the last one also under `finishFlush`), its output pushed in `chunkSize` pieces; an
 * engine error destroys the stream with it.
 */
class ZlibBase extends Transform {
	bytesWritten = 0;
	_handle: Engine | null;
	_chunkSize: number;
	_defaultFlushFlag: number;
	_finishFlushFlag: number;
	_defaultFullFlushFlag: number;
	_maxOutputLength: number;

	constructor(opts: Dynamic, handle: Engine, options: StreamOptions, fullFlush: number) {
		if (opts?.encoding || opts?.objectMode || opts?.writableObjectMode) {
			opts = { ...opts, encoding: null, objectMode: false, writableObjectMode: false };
		}
		super({ autoDestroy: true, ...opts });
		this._handle = handle;
		this._chunkSize = options.chunkSize;
		this._defaultFlushFlag = options.flush;
		this._finishFlushFlag = options.finishFlush;
		this._defaultFullFlushFlag = fullFlush;
		this._maxOutputLength = options.maxOutputLength;
	}

	_transform(chunk: Dynamic, _encoding: string, callback: (error?: unknown) => void): void {
		let flushFlag = this._defaultFlushFlag;
		// A zero-length chunk from `flush()` carries its flush kind.
		if (typeof chunk[kFlushFlag] === "number") flushFlag = chunk[kFlushFlag];
		// The last chunk also applies `finishFlush`, unless its own kind flushes more.
		if (this.writableEnded && this.writableLength === chunk.byteLength && FLUSHINESS[this._finishFlushFlag] > FLUSHINESS[flushFlag]) {
			flushFlag = this._finishFlushFlag;
		}
		const handle = this._handle;
		if (handle === null) {
			nextTick(callback);
			return;
		}
		try {
			handle.write(chunk, flushFlag, bytes => {
				for (let offset = 0; offset < bytes.length; offset += this._chunkSize) {
					this.push(Buffer.from(bytes.buffer, bytes.byteOffset + offset, Math.min(this._chunkSize, bytes.length - offset)));
				}
			});
		} catch (error) {
			callback(error);
			return;
		}
		this.bytesWritten += chunk.byteLength;
		callback();
	}

	_flush(callback: (error?: unknown) => void): void {
		this._transform(Buffer.alloc(0), "", callback);
	}

	_final(callback: (error?: unknown) => void): void {
		callback();
	}

	/** Flushes pending output with `kind` (by default a full flush), then calls back. */
	flush(kind?: Dynamic, callback?: Dynamic): void {
		if (typeof kind === "function" || (kind === undefined && !callback)) {
			callback = kind;
			kind = this._defaultFullFlushFlag;
		}
		if (this.writableFinished) {
			if (callback) nextTick(callback);
		} else if (this.writableEnded) {
			if (callback) this.once("end", callback);
		} else {
			this.write(kFlushBuffers[kind], "", callback);
		}
	}

	/** Destroys the stream; `callback` runs once it has finished. */
	close(callback?: Dynamic): void {
		if (callback) finished(this, callback);
		this.destroy();
	}

	_destroy(err: Dynamic, callback: (error?: unknown) => void): void {
		this._handle = null;
		callback(err);
	}

	/** Starts the stream over, discarding the engine's state. */
	reset(): void {
		if (this._handle === null) throw new Error("zlib binding closed");
		this._handle.reset();
	}
}

/** Node's `Zlib`: a ZlibBase over one of the seven zlib modes. */
class Zlib extends ZlibBase {
	_level: number;
	_strategy: number;

	constructor(opts: Dynamic, mode: number) {
		const params = deflateParams(opts, mode);
		super(opts, new ZlibEngine(params), params, Z_FULL_FLUSH);
		this._level = params.level;
		this._strategy = params.strategy;
	}
}

/** Node's `Brotli`: a ZlibBase over a libbrotli encoder or decoder. */
class Brotli extends ZlibBase {
	constructor(opts: Dynamic, mode: number) {
		const params = brotliParams(opts, mode);
		super(opts, new BrotliEngine(params), params, BROTLI_OPERATION_FLUSH);
	}
}

/** zlib-format compression stream. */
export class Deflate extends Zlib {
	constructor(opts?: unknown) { super(opts, DEFLATE); }
}
/** zlib-format decompression stream. */
export class Inflate extends Zlib {
	constructor(opts?: unknown) { super(opts, INFLATE); }
}
/** gzip compression stream. */
export class Gzip extends Zlib {
	constructor(opts?: unknown) { super(opts, GZIP); }
}
/** gzip decompression stream, including concatenated members. */
export class Gunzip extends Zlib {
	constructor(opts?: unknown) { super(opts, GUNZIP); }
}
/** Raw deflate compression stream. */
export class DeflateRaw extends Zlib {
	constructor(opts?: unknown) { super(opts, DEFLATERAW); }
}
/** Raw deflate decompression stream. */
export class InflateRaw extends Zlib {
	constructor(opts?: unknown) { super(opts, INFLATERAW); }
}
/** Decompression stream for gzip or zlib input, told apart by the header. */
export class Unzip extends Zlib {
	constructor(opts?: unknown) { super(opts, UNZIP); }
}
/** Brotli compression stream. */
export class BrotliCompress extends Brotli {
	constructor(opts?: unknown) { super(opts, BROTLI_ENCODE); }
}
/** Brotli decompression stream. */
export class BrotliDecompress extends Brotli {
	constructor(opts?: unknown) { super(opts, BROTLI_DECODE); }
}

export function createDeflate(options?: unknown): Deflate { return new Deflate(options); }
export function createInflate(options?: unknown): Inflate { return new Inflate(options); }
export function createGzip(options?: unknown): Gzip { return new Gzip(options); }
export function createGunzip(options?: unknown): Gunzip { return new Gunzip(options); }
export function createDeflateRaw(options?: unknown): DeflateRaw { return new DeflateRaw(options); }
export function createInflateRaw(options?: unknown): InflateRaw { return new InflateRaw(options); }
export function createUnzip(options?: unknown): Unzip { return new Unzip(options); }
export function createBrotliCompress(options?: unknown): BrotliCompress { return new BrotliCompress(options); }
export function createBrotliDecompress(options?: unknown): BrotliDecompress { return new BrotliDecompress(options); }


function zlibBufferSync(mode: number, buffer: unknown, opts: unknown): Buffer {
	const params = zlibParams(opts, mode);
	let input: Uint8Array;
	if (typeof buffer === "string") input = Buffer.from(buffer);
	else if (ArrayBuffer.isView(buffer) || buffer instanceof ArrayBuffer) input = bytesOf(buffer);
	else throw invalidArgType("buffer", ["string", "Buffer", "TypedArray", "DataView", "ArrayBuffer"], buffer);
	const result = zlibRun(params, input);
	if (result instanceof Error) throw result;
	return result;
}

/** The callback form: validation throws synchronously, the result or engine error arrives on the next tick. */
function zlibBuffer(mode: number, buffer: unknown, opts: unknown, callback: unknown): void {
	if (typeof opts === "function") {
		callback = opts;
		opts = {};
	}
	const params = zlibParams(opts, mode);
	validateFunction(callback, "callback");
	let input: Uint8Array;
	// The input goes through stream.end(chunk), where a null or undefined chunk writes nothing.
	if (buffer === null || buffer === undefined) input = new Uint8Array(0);
	else if (typeof buffer === "string") input = Buffer.from(buffer);
	else if (ArrayBuffer.isView(buffer) || buffer instanceof ArrayBuffer) input = bytesOf(buffer);
	else throw invalidArgType("chunk", ["string", "Buffer", "TypedArray", "DataView"], buffer);
	const result = zlibRun(params, input);
	if (result instanceof Error) nextTick(callback as Callback, result);
	else nextTick(callback as Callback, null, result);
}

export function zstdCompressSync(buffer: unknown, opts?: unknown): Buffer { return zlibBufferSync(constants.ZSTD_COMPRESS, buffer, opts); }
export function zstdDecompressSync(buffer: unknown, opts?: unknown): Buffer { return zlibBufferSync(constants.ZSTD_DECOMPRESS, buffer, opts); }
export function zstdCompress(buffer: unknown, opts: unknown, callback?: unknown): void { zlibBuffer(constants.ZSTD_COMPRESS, buffer, opts, callback); }
export function zstdDecompress(buffer: unknown, opts: unknown, callback?: unknown): void { zlibBuffer(constants.ZSTD_DECOMPRESS, buffer, opts, callback); }

export function brotliCompressSync(buffer: unknown, opts?: unknown): Buffer { return zlibBufferSync(BROTLI_ENCODE, buffer, opts); }
export function brotliDecompressSync(buffer: unknown, opts?: unknown): Buffer { return zlibBufferSync(BROTLI_DECODE, buffer, opts); }
export function brotliCompress(buffer: unknown, opts: unknown, callback?: unknown): void { zlibBuffer(BROTLI_ENCODE, buffer, opts, callback); }
export function brotliDecompress(buffer: unknown, opts: unknown, callback?: unknown): void { zlibBuffer(BROTLI_DECODE, buffer, opts, callback); }

export function deflateSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(DEFLATE, buffer, opts);
}
export function inflateSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(INFLATE, buffer, opts);
}
export function gzipSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(GZIP, buffer, opts);
}
export function gunzipSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(GUNZIP, buffer, opts);
}
export function deflateRawSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(DEFLATERAW, buffer, opts);
}
export function inflateRawSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(INFLATERAW, buffer, opts);
}
export function unzipSync(buffer: unknown, opts?: unknown): Buffer {
	return zlibBufferSync(UNZIP, buffer, opts);
}

export function deflate(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(DEFLATE, buffer, opts, callback);
}
export function inflate(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(INFLATE, buffer, opts, callback);
}
export function gzip(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(GZIP, buffer, opts, callback);
}
export function gunzip(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(GUNZIP, buffer, opts, callback);
}
export function deflateRaw(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(DEFLATERAW, buffer, opts, callback);
}
export function inflateRaw(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(INFLATERAW, buffer, opts, callback);
}
export function unzip(buffer: unknown, opts: unknown, callback?: unknown): void {
	zlibBuffer(UNZIP, buffer, opts, callback);
}

/** CRC-32 of `data` (strings as UTF-8), continuing from `value`. */
export function crc32(data: unknown, value: unknown = 0): number {
	if (typeof data !== "string" && !ArrayBuffer.isView(data)) {
		throw invalidArgType("data", ["Buffer", "TypedArray", "DataView", "string"], data);
	}
	validateUint32(value, "value");
	return zlibpy.crc32(typeof data === "string" ? Buffer.from(data) : bytesOf(data), value);
}

const zlib = {
	Deflate, Inflate, Gzip, Gunzip, DeflateRaw, InflateRaw, Unzip, BrotliCompress, BrotliDecompress,
	createDeflate, createInflate, createGzip, createGunzip, createDeflateRaw, createInflateRaw, createUnzip,
	createBrotliCompress, createBrotliDecompress,
	brotliCompress, brotliCompressSync, brotliDecompress, brotliDecompressSync,
	ZstdCompress, ZstdDecompress, createZstdCompress, createZstdDecompress,
	zstdCompress, zstdCompressSync, zstdDecompress, zstdDecompressSync,
	crc32,
	deflate,
	deflateSync,
	gzip,
	gzipSync,
	deflateRaw,
	deflateRawSync,
	unzip,
	unzipSync,
	inflate,
	inflateSync,
	gunzip,
	gunzipSync,
	inflateRaw,
	inflateRawSync,
	constants,
	codes,
};

// Deprecated aliases: every non-Brotli constant as a hidden property of the module object.
for (let index = 0, items = ObjectEntries(constants); index < items.length; index++) {
	const key = items[index][0], value = items[index][1];
	if (StringPrototypeStartsWith(key, "BROTLI")) continue;
	ObjectDefineProperty(zlib, key, { value, enumerable: false, writable: false });
}

export default zlib;
