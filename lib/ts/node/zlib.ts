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

import * as operator from "py:_operator";
import * as builtins from "py:builtins";
import * as zlibpy from "py:zlib";
import * as brotli from "internal:brotli";
import { Buffer } from "node:buffer";
import { Transform, finished } from "node:stream";
import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { nextTick } from "internal:loop";
import { callKw } from "internal:pyutil";
import { validateFunction, validateNumber, validateUint32 } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type Callback = (this: unknown, ...args: unknown[]) => void;

/** A Uint8Array over the bytes of an ArrayBuffer or view, without copying. */
function bytesOf(value: ArrayBuffer | ArrayBufferView): Uint8Array {
	if (value instanceof Uint8Array) return value;
	if (value instanceof ArrayBuffer) return new Uint8Array(value);
	return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
}

/** zlib's `ZLIB_VERNUM` for the linked library, from its "1.2.12"-style version string. */
function zlibVernum(): number {
	const [major = 0, minor = 0, revision = 0, subrevision = 0] = String(zlibpy.ZLIB_RUNTIME_VERSION).split(".").map(Number);
	return (major << 12) | (minor << 8) | (revision << 4) | subrevision;
}

export const constants = {
	Z_NO_FLUSH: 0,
	Z_PARTIAL_FLUSH: 1,
	Z_SYNC_FLUSH: 2,
	Z_FULL_FLUSH: 3,
	Z_FINISH: 4,
	Z_BLOCK: 5,
	Z_OK: 0,
	Z_STREAM_END: 1,
	Z_NEED_DICT: 2,
	Z_ERRNO: -1,
	Z_STREAM_ERROR: -2,
	Z_DATA_ERROR: -3,
	Z_MEM_ERROR: -4,
	Z_BUF_ERROR: -5,
	Z_VERSION_ERROR: -6,
	Z_NO_COMPRESSION: 0,
	Z_BEST_SPEED: 1,
	Z_BEST_COMPRESSION: 9,
	Z_DEFAULT_COMPRESSION: -1,
	Z_FILTERED: 1,
	Z_HUFFMAN_ONLY: 2,
	Z_RLE: 3,
	Z_FIXED: 4,
	Z_DEFAULT_STRATEGY: 0,
	ZLIB_VERNUM: zlibVernum(),
	DEFLATE: 1,
	INFLATE: 2,
	GZIP: 3,
	GUNZIP: 4,
	DEFLATERAW: 5,
	INFLATERAW: 6,
	UNZIP: 7,
	BROTLI_DECODE: 8,
	BROTLI_ENCODE: 9,
	ZSTD_DECOMPRESS: 11,
	ZSTD_COMPRESS: 10,
	Z_MIN_WINDOWBITS: 8,
	Z_MAX_WINDOWBITS: 15,
	Z_DEFAULT_WINDOWBITS: 15,
	Z_MIN_CHUNK: 64,
	Z_MAX_CHUNK: Infinity,
	Z_DEFAULT_CHUNK: 16384,
	Z_MIN_MEMLEVEL: 1,
	Z_MAX_MEMLEVEL: 9,
	Z_DEFAULT_MEMLEVEL: 8,
	Z_MIN_LEVEL: -1,
	Z_MAX_LEVEL: 9,
	Z_DEFAULT_LEVEL: -1,
	BROTLI_OPERATION_PROCESS: 0,
	BROTLI_OPERATION_FLUSH: 1,
	BROTLI_OPERATION_FINISH: 2,
	BROTLI_OPERATION_EMIT_METADATA: 3,
	BROTLI_PARAM_MODE: 0,
	BROTLI_MODE_GENERIC: 0,
	BROTLI_MODE_TEXT: 1,
	BROTLI_MODE_FONT: 2,
	BROTLI_DEFAULT_MODE: 0,
	BROTLI_PARAM_QUALITY: 1,
	BROTLI_MIN_QUALITY: 0,
	BROTLI_MAX_QUALITY: 11,
	BROTLI_DEFAULT_QUALITY: 11,
	BROTLI_PARAM_LGWIN: 2,
	BROTLI_MIN_WINDOW_BITS: 10,
	BROTLI_MAX_WINDOW_BITS: 24,
	BROTLI_LARGE_MAX_WINDOW_BITS: 30,
	BROTLI_DEFAULT_WINDOW: 22,
	BROTLI_PARAM_LGBLOCK: 3,
	BROTLI_MIN_INPUT_BLOCK_BITS: 16,
	BROTLI_MAX_INPUT_BLOCK_BITS: 24,
	BROTLI_PARAM_DISABLE_LITERAL_CONTEXT_MODELING: 4,
	BROTLI_PARAM_SIZE_HINT: 5,
	BROTLI_PARAM_LARGE_WINDOW: 6,
	BROTLI_PARAM_NPOSTFIX: 7,
	BROTLI_PARAM_NDIRECT: 8,
	BROTLI_DECODER_RESULT_ERROR: 0,
	BROTLI_DECODER_RESULT_SUCCESS: 1,
	BROTLI_DECODER_RESULT_NEEDS_MORE_INPUT: 2,
	BROTLI_DECODER_RESULT_NEEDS_MORE_OUTPUT: 3,
	BROTLI_DECODER_PARAM_DISABLE_RING_BUFFER_REALLOCATION: 0,
	BROTLI_DECODER_PARAM_LARGE_WINDOW: 1,
	BROTLI_DECODER_NO_ERROR: 0,
	BROTLI_DECODER_SUCCESS: 1,
	BROTLI_DECODER_NEEDS_MORE_INPUT: 2,
	BROTLI_DECODER_NEEDS_MORE_OUTPUT: 3,
	BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_NIBBLE: -1,
	BROTLI_DECODER_ERROR_FORMAT_RESERVED: -2,
	BROTLI_DECODER_ERROR_FORMAT_EXUBERANT_META_NIBBLE: -3,
	BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_ALPHABET: -4,
	BROTLI_DECODER_ERROR_FORMAT_SIMPLE_HUFFMAN_SAME: -5,
	BROTLI_DECODER_ERROR_FORMAT_CL_SPACE: -6,
	BROTLI_DECODER_ERROR_FORMAT_HUFFMAN_SPACE: -7,
	BROTLI_DECODER_ERROR_FORMAT_CONTEXT_MAP_REPEAT: -8,
	BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_1: -9,
	BROTLI_DECODER_ERROR_FORMAT_BLOCK_LENGTH_2: -10,
	BROTLI_DECODER_ERROR_FORMAT_TRANSFORM: -11,
	BROTLI_DECODER_ERROR_FORMAT_DICTIONARY: -12,
	BROTLI_DECODER_ERROR_FORMAT_WINDOW_BITS: -13,
	BROTLI_DECODER_ERROR_FORMAT_PADDING_1: -14,
	BROTLI_DECODER_ERROR_FORMAT_PADDING_2: -15,
	BROTLI_DECODER_ERROR_FORMAT_DISTANCE: -16,
	BROTLI_DECODER_ERROR_DICTIONARY_NOT_SET: -19,
	BROTLI_DECODER_ERROR_INVALID_ARGUMENTS: -20,
	BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MODES: -21,
	BROTLI_DECODER_ERROR_ALLOC_TREE_GROUPS: -22,
	BROTLI_DECODER_ERROR_ALLOC_CONTEXT_MAP: -25,
	BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_1: -26,
	BROTLI_DECODER_ERROR_ALLOC_RING_BUFFER_2: -27,
	BROTLI_DECODER_ERROR_ALLOC_BLOCK_TYPE_TREES: -30,
	BROTLI_DECODER_ERROR_UNREACHABLE: -31,
	ZSTD_e_continue: 0,
	ZSTD_e_flush: 1,
	ZSTD_e_end: 2,
	ZSTD_fast: 1,
	ZSTD_dfast: 2,
	ZSTD_greedy: 3,
	ZSTD_lazy: 4,
	ZSTD_lazy2: 5,
	ZSTD_btlazy2: 6,
	ZSTD_btopt: 7,
	ZSTD_btultra: 8,
	ZSTD_btultra2: 9,
	ZSTD_c_compressionLevel: 100,
	ZSTD_c_windowLog: 101,
	ZSTD_c_hashLog: 102,
	ZSTD_c_chainLog: 103,
	ZSTD_c_searchLog: 104,
	ZSTD_c_minMatch: 105,
	ZSTD_c_targetLength: 106,
	ZSTD_c_strategy: 107,
	ZSTD_c_enableLongDistanceMatching: 160,
	ZSTD_c_ldmHashLog: 161,
	ZSTD_c_ldmMinMatch: 162,
	ZSTD_c_ldmBucketSizeLog: 163,
	ZSTD_c_ldmHashRateLog: 164,
	ZSTD_c_contentSizeFlag: 200,
	ZSTD_c_checksumFlag: 201,
	ZSTD_c_dictIDFlag: 202,
	ZSTD_c_nbWorkers: 400,
	ZSTD_c_jobSize: 401,
	ZSTD_c_overlapLog: 402,
	ZSTD_d_windowLogMax: 100,
	ZSTD_CLEVEL_DEFAULT: 3,
	ZSTD_error_no_error: 0,
	ZSTD_error_GENERIC: 1,
	ZSTD_error_prefix_unknown: 10,
	ZSTD_error_version_unsupported: 12,
	ZSTD_error_frameParameter_unsupported: 14,
	ZSTD_error_frameParameter_windowTooLarge: 16,
	ZSTD_error_corruption_detected: 20,
	ZSTD_error_checksum_wrong: 22,
	ZSTD_error_literals_headerWrong: 24,
	ZSTD_error_dictionary_corrupted: 30,
	ZSTD_error_dictionary_wrong: 32,
	ZSTD_error_dictionaryCreation_failed: 34,
	ZSTD_error_parameter_unsupported: 40,
	ZSTD_error_parameter_combination_unsupported: 41,
	ZSTD_error_parameter_outOfBound: 42,
	ZSTD_error_tableLog_tooLarge: 44,
	ZSTD_error_maxSymbolValue_tooLarge: 46,
	ZSTD_error_maxSymbolValue_tooSmall: 48,
	ZSTD_error_stabilityCondition_notRespected: 50,
	ZSTD_error_stage_wrong: 60,
	ZSTD_error_init_missing: 62,
	ZSTD_error_memory_allocation: 64,
	ZSTD_error_workSpace_tooSmall: 66,
	ZSTD_error_dstSize_tooSmall: 70,
	ZSTD_error_srcSize_wrong: 72,
	ZSTD_error_dstBuffer_null: 74,
	ZSTD_error_noForwardProgress_destFull: 80,
	ZSTD_error_noForwardProgress_inputEmpty: 82,
};

const {
	Z_NO_FLUSH,
	Z_BLOCK,
	Z_FULL_FLUSH,
	Z_FINISH,
	Z_DEFAULT_CHUNK,
	Z_MIN_CHUNK,
	Z_MIN_WINDOWBITS,
	Z_MAX_WINDOWBITS,
	Z_MIN_LEVEL,
	Z_MAX_LEVEL,
	Z_MIN_MEMLEVEL,
	Z_MAX_MEMLEVEL,
	Z_DEFAULT_COMPRESSION,
	Z_DEFAULT_STRATEGY,
	Z_DEFAULT_WINDOWBITS,
	Z_DEFAULT_MEMLEVEL,
	Z_FIXED,
	Z_NEED_DICT,
	Z_BUF_ERROR,
	DEFLATE,
	INFLATE,
	GZIP,
	GUNZIP,
	DEFLATERAW,
	INFLATERAW,
	UNZIP,
	BROTLI_DECODE,
	BROTLI_ENCODE,
	BROTLI_OPERATION_PROCESS,
	BROTLI_OPERATION_FLUSH,
	BROTLI_OPERATION_FINISH,
	BROTLI_OPERATION_EMIT_METADATA,
} = constants;

/** Return-code names and their reverse mapping, like Node's frozen `zlib.codes`. */
const codesTable: Record<string, string | number> = {
	Z_OK: constants.Z_OK,
	Z_STREAM_END: constants.Z_STREAM_END,
	Z_NEED_DICT: constants.Z_NEED_DICT,
	Z_ERRNO: constants.Z_ERRNO,
	Z_STREAM_ERROR: constants.Z_STREAM_ERROR,
	Z_DATA_ERROR: constants.Z_DATA_ERROR,
	Z_MEM_ERROR: constants.Z_MEM_ERROR,
	Z_BUF_ERROR: constants.Z_BUF_ERROR,
	Z_VERSION_ERROR: constants.Z_VERSION_ERROR,
};
for (const key of Object.keys(codesTable)) codesTable[codesTable[key]] = key;
export const codes = Object.freeze(codesTable);

/** Node's buffer.kMaxLength. */
const kMaxLength = 2 ** 53 - 1;

function validateFiniteNumber(number: unknown, name: string): boolean {
	if (number === undefined) return false;
	if (Number.isFinite(number)) return true;
	if (Number.isNaN(number)) return false;
	validateNumber(number, name);
	throw outOfRange(name, "a finite number", number);
}

/** A numeric option inside [lower, upper], or `def` when it is missing or NaN. */
function checkRangesOrGetDefault(number: unknown, name: string, lower: number, upper: number, def: number): number {
	if (!validateFiniteNumber(number, name)) return def;
	if ((number as number) < lower || (number as number) > upper) throw outOfRange(name, `>= ${lower} and <= ${upper}`, number);
	return number as number;
}

/** The options every zlib and Brotli stream reads (Node's ZlibBase). */
interface StreamOptions {
	chunkSize: number;
	flush: number;
	finishFlush: number;
	maxOutputLength: number;
}

interface ZlibParams extends StreamOptions {
	mode: number;
	windowBits: number;
	level: number;
	memLevel: number;
	strategy: number;
	dictionary: Uint8Array | undefined;
}

interface BrotliParams extends StreamOptions {
	mode: number;
	/** `BROTLI_PARAM_*` (encoder) or `BROTLI_DECODER_PARAM_*` (decoder) settings, in key order. */
	settings: [number, number][];
}

/**
 * Node's ZlibBase options, validated in its order: `chunkSize`, then `flush` and
 * `finishFlush` within `[lowest, highest]`, then `maxOutputLength`.
 */
function streamOptions(opts: Dynamic, [lowest, highest]: [number, number], flush: number, finishFlush: number): StreamOptions {
	let chunkSize = Z_DEFAULT_CHUNK;
	let maxOutputLength = kMaxLength;
	if (opts) {
		if (validateFiniteNumber(opts.chunkSize, "options.chunkSize")) {
			chunkSize = opts.chunkSize;
			if (chunkSize < Z_MIN_CHUNK) throw outOfRange("options.chunkSize", `>= ${Z_MIN_CHUNK}`, chunkSize);
		}
		flush = checkRangesOrGetDefault(opts.flush, "options.flush", lowest, highest, flush);
		finishFlush = checkRangesOrGetDefault(opts.finishFlush, "options.finishFlush", lowest, highest, finishFlush);
		maxOutputLength = checkRangesOrGetDefault(opts.maxOutputLength, "options.maxOutputLength", 1, kMaxLength, kMaxLength);
	}
	return { chunkSize, flush: Math.trunc(flush), finishFlush: Math.trunc(finishFlush), maxOutputLength };
}

/** The highest `BROTLI_PARAM_*` key. */
const kMaxBrotliParam = constants.BROTLI_PARAM_NDIRECT;

/** Validates Brotli options like Node's `Brotli` constructor, then the ZlibBase options. */
function brotliParams(opts: Dynamic, mode: number): BrotliParams {
	const settings: [number, number][] = [];
	const params = opts?.params;
	if (params) {
		const seen = new Set<number>();
		for (const origKey in params) {
			if (!Object.hasOwn(params, origKey)) continue;
			const key = +origKey;
			if (Number.isNaN(key) || key < 0 || key > kMaxBrotliParam || seen.has(key)) {
				throw codedError("ERR_BROTLI_INVALID_PARAM", `${origKey} is not a valid Brotli parameter`, RangeError);
			}
			const value = params[origKey];
			if (typeof value !== "number" && typeof value !== "boolean") throw invalidArgType("options.params[key]", "number", value);
			seen.add(key);
			settings.push([key, Number(value) >>> 0]);
		}
	}
	const bounds: [number, number] = [BROTLI_OPERATION_PROCESS, BROTLI_OPERATION_EMIT_METADATA];
	return { mode, settings, ...streamOptions(opts, bounds, BROTLI_OPERATION_PROCESS, BROTLI_OPERATION_FINISH) };
}

interface ZstdParams {
	mode: number;
	maxOutputLength: number;
	zstdOptions: Dynamic;
	chunkSize: number;
}

function zstdParams(opts: Dynamic, mode: number): ZstdParams {
	const maxOutputLength = checkRangesOrGetDefault(opts?.maxOutputLength, "options.maxOutputLength", 1, 2 ** 32, 2 ** 32);
	const chunkSize = checkRangesOrGetDefault(opts?.chunkSize, "options.chunkSize", Z_MIN_CHUNK, kMaxLength, 16384);
	const zstdOptions = builtins.dict();
	const params = opts?.params;
	for (const key in params) {
		if (!Object.hasOwn(params, key)) continue;
		const id = Number(key);
		const valid = mode === constants.ZSTD_COMPRESS
			? (id >= 100 && id <= 107) || (id >= 160 && id <= 164) || (id >= 200 && id <= 202) || (id >= 400 && id <= 402)
			: id === constants.ZSTD_d_windowLogMax;
		if (!Number.isInteger(id) || !valid) throw codedError("ERR_ZSTD_INVALID_PARAM", `${key} is not a valid zstd parameter`, RangeError);
		const value = params[key];
		if (typeof value !== "number" && typeof value !== "boolean") throw invalidArgType("options.params[key]", "number", value);
		operator.setitem(zstdOptions, id, Number(value) | 0);
	}
	return { mode, maxOutputLength, chunkSize, zstdOptions };
}

/** Validates options in the same order as Node's Zlib, Brotli and ZlibBase constructors. */
function zlibParams(opts: Dynamic, mode: number): ZlibParams | ZstdParams | BrotliParams {
	if (mode === constants.ZSTD_COMPRESS || mode === constants.ZSTD_DECOMPRESS) return zstdParams(opts, mode);
	if (mode === BROTLI_ENCODE || mode === BROTLI_DECODE) return brotliParams(opts, mode);
	return deflateParams(opts, mode);
}

/** The zlib modes' options (Node's `Zlib` constructor), then the ZlibBase ones. */
function deflateParams(opts: Dynamic, mode: number): ZlibParams {
	let windowBits = Z_DEFAULT_WINDOWBITS;
	let level = Z_DEFAULT_COMPRESSION;
	let memLevel = Z_DEFAULT_MEMLEVEL;
	let strategy = Z_DEFAULT_STRATEGY;
	let dictionary: Uint8Array | undefined;
	if (opts) {
		if (mode === DEFLATERAW && opts.windowBits === 8) opts.windowBits = 9;
		// For decompression, windowBits 0 means "use the window size from the stream header".
		if ((opts.windowBits == null || opts.windowBits === 0) && (mode === INFLATE || mode === GUNZIP || mode === UNZIP)) {
			windowBits = 0;
		} else {
			// `{ windowBits: 8 }` is valid for deflate but not gzip.
			const min = Z_MIN_WINDOWBITS + (mode === GZIP ? 1 : 0);
			windowBits = checkRangesOrGetDefault(opts.windowBits, "options.windowBits", min, Z_MAX_WINDOWBITS, Z_DEFAULT_WINDOWBITS);
		}
		level = checkRangesOrGetDefault(opts.level, "options.level", Z_MIN_LEVEL, Z_MAX_LEVEL, Z_DEFAULT_COMPRESSION);
		memLevel = checkRangesOrGetDefault(opts.memLevel, "options.memLevel", Z_MIN_MEMLEVEL, Z_MAX_MEMLEVEL, Z_DEFAULT_MEMLEVEL);
		strategy = checkRangesOrGetDefault(opts.strategy, "options.strategy", Z_DEFAULT_STRATEGY, Z_FIXED, Z_DEFAULT_STRATEGY);
		const dict = opts.dictionary;
		if (dict !== undefined) {
			if (ArrayBuffer.isView(dict) || dict instanceof ArrayBuffer) dictionary = bytesOf(dict);
			else throw invalidArgType("options.dictionary", ["Buffer", "TypedArray", "DataView", "ArrayBuffer"], dict);
		}
	}
	// The native binding reads these as int32s.
	return {
		mode,
		windowBits: Math.trunc(windowBits),
		level: Math.trunc(level),
		memLevel: Math.trunc(memLevel),
		strategy: Math.trunc(strategy),
		dictionary,
		...streamOptions(opts, [Z_NO_FLUSH, Z_BLOCK], Z_NO_FLUSH, Z_FINISH),
	};
}

function bufferTooLarge(maxOutputLength: number): Error {
	return codedError("ERR_BUFFER_TOO_LARGE", `Cannot create a Buffer larger than ${maxOutputLength} bytes`, RangeError);
}

function engineError(message: string, errno: number): Error {
	const err: Dynamic = new Error(message);
	err.errno = errno;
	err.code = codes[errno];
	return err;
}

// Texts CPython substitutes when zlib leaves `strm.msg` unset; Node reports those as "Zlib error".
const pythonDefaultMessages = ["incomplete or truncated stream", "inconsistent stream state", "invalid input data"];

/** Node's error for a `zlib.error` ("Error -3 while decompressing data: incorrect header check"). */
function fromPythonError(e: Dynamic): Error {
	const match = /^Error (-?\d+) while ([^:]*)(?:: (.*))?$/s.exec(String(builtins.str(e)));
	if (match === null) throw e;
	const errno = Number(match[1]);
	if (match[2] === "setting zdict") return engineError("Bad dictionary", Z_NEED_DICT);
	if (errno === Z_NEED_DICT) return engineError("Missing dictionary", Z_NEED_DICT);
	const detail = match[3];
	return engineError(detail === undefined || pythonDefaultMessages.includes(detail) ? "Zlib error" : detail, errno);
}

function compress(params: ZlibParams, input: Uint8Array): Buffer | Error {
	const { mode, windowBits } = params;
	const wbits = mode === GZIP ? windowBits + 16 : mode === DEFLATERAW ? -windowBits : windowBits;
	// Node hands the dictionary to zlib only for the zlib and raw formats.
	const zdict = mode === GZIP ? undefined : params.dictionary;
	const engine = callKw(zlibpy.compressobj, [params.level, zlibpy.DEFLATED, wbits, params.memLevel, params.strategy], { zdict });
	const output = operator.concat(engine.compress(input), engine.flush(params.finishFlush));
	if (builtins.len(output) > params.maxOutputLength) return bufferTooLarge(params.maxOutputLength);
	return Buffer.from(output);
}

/**
 * Inflates like node_zlib.cc: unzip picks gzip on the 1f 8b magic, gzip input may hold
 * several members (trailing zero bytes are padding), and with Z_FINISH an incomplete
 * stream is "unexpected end of file".
 */
function decompress(params: ZlibParams, input: Uint8Array): Buffer | Error {
	const { mode, windowBits, maxOutputLength } = params;
	const wbits = mode === GUNZIP ? windowBits + 16 : mode === UNZIP ? windowBits + 32 : mode === INFLATERAW ? -windowBits : windowBits;
	const gunzip = mode === GUNZIP || (mode === UNZIP && input.length >= 2 && input[0] === 0x1f && input[1] === 0x8b);
	const zdict = gunzip ? undefined : params.dictionary;
	const parts: Dynamic[] = [];
	let total = 0;
	let data: Dynamic = input;
	while (true) {
		const engine = callKw(zlibpy.decompressobj, [wbits], { zdict });
		// One byte past the limit is enough to tell an oversized result.
		const limit = maxOutputLength < kMaxLength ? maxOutputLength - total + 1 : 0;
		let output: Dynamic;
		try {
			output = engine.decompress(data, limit);
		} catch (e) {
			if (!(e instanceof zlibpy.error)) throw e;
			return fromPythonError(e);
		}
		parts.push(output);
		total += builtins.len(output);
		if (total > maxOutputLength) return bufferTooLarge(maxOutputLength);
		if (!engine.eof) {
			if (params.finishFlush === Z_FINISH) return engineError("unexpected end of file", Z_BUF_ERROR);
			break;
		}
		data = engine.unused_data;
		if (!gunzip || builtins.len(data) === 0 || operator.getitem(data, 0) === 0) break;
	}
	return Buffer.from(parts.length === 1 ? parts[0] : builtins.bytes().join(parts));
}

/** A native zstd context. A decoder may receive several frames split across writes. */
class ZstdCodec {
	readonly #zstd = builtins.__import__("_zstd");
	#engine: Dynamic;
	#remaining: number;

	constructor(readonly params: ZstdParams) {
		this.#remaining = params.maxOutputLength;
		this.#engine = this.#create();
	}

	#create(): Dynamic {
		const ctor = this.params.mode === constants.ZSTD_COMPRESS ? this.#zstd.ZstdCompressor : this.#zstd.ZstdDecompressor;
		return callKw(ctor, [], { options: this.params.zstdOptions });
	}

	push(input: Uint8Array, final: boolean, emit: (chunk: Buffer) => void): void {
		const output = (bytes: Dynamic) => {
			const n = builtins.len(bytes);
			if (n > this.#remaining) throw bufferTooLarge(this.params.maxOutputLength);
			this.#remaining -= n;
			if (n) emit(Buffer.from(bytes));
		};
		if (this.params.mode === constants.ZSTD_COMPRESS) {
			output(this.#engine.compress(input, final ? this.#zstd.ZstdCompressor.FLUSH_FRAME : this.#zstd.ZstdCompressor.CONTINUE));
			return;
		}
		let data: Dynamic = input;
		while (builtins.len(data) || (!this.#engine.eof && !this.#engine.needs_input)) {
			if (this.#engine.eof) this.#engine = this.#create();
			const bytes = this.#engine.decompress(data, Math.min(this.params.chunkSize, this.#remaining + 1));
			output(bytes);
			data = this.#engine.eof ? this.#engine.unused_data : EMPTY;
		}
	}
}

const EMPTY = new Uint8Array(0);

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

// ── Streams (Node's ZlibBase, Zlib and Brotli) ───────────────────────────────────────────

/** An incremental codec behind a stream: `write` processes `input` under the flush kind `flush`. */
interface Engine {
	/** Emits the output of `input`; throws the stream's error (an `Error` with `errno` and `code`). */
	write(input: Uint8Array, flush: number, emit: (bytes: Uint8Array) => void): void;
	/** Starts the stream over, as `zlib.reset()`. */
	reset(): void;
}

/**
 * The seven zlib modes over Python's `compressobj`/`decompressobj`, as node_zlib.cc runs
 * them: more gzip input after a member's end (across writes too) starts the next member
 * unless it is a zero byte (padding), other formats ignore what follows their end, unzip
 * reads gzip after the 1f 8b magic, and the finishing flush of a truncated stream is
 * "unexpected end of file".
 */
class ZlibEngine implements Engine {
	readonly #compressing: boolean;
	#engine: Dynamic;
	#ended = false;
	/** The stream's first two bytes, which tell unzip's gzip from zlib. */
	#head: number[] = [];

	constructor(readonly params: ZlibParams) {
		const { mode } = params;
		this.#compressing = mode === DEFLATE || mode === GZIP || mode === DEFLATERAW;
		this.#engine = this.#create();
	}

	#create(): Dynamic {
		const { mode, windowBits, dictionary } = this.params;
		if (this.#compressing) {
			const wbits = mode === GZIP ? windowBits + 16 : mode === DEFLATERAW ? -windowBits : windowBits;
			// Node hands the dictionary to zlib only for the zlib and raw formats.
			const zdict = mode === GZIP ? undefined : dictionary;
			const { level, memLevel, strategy } = this.params;
			return callKw(zlibpy.compressobj, [level, zlibpy.DEFLATED, wbits, memLevel, strategy], { zdict });
		}
		const wbits = mode === GUNZIP ? windowBits + 16 : mode === UNZIP ? windowBits + 32 : mode === INFLATERAW ? -windowBits : windowBits;
		return callKw(zlibpy.decompressobj, [wbits], { zdict: mode === GUNZIP ? undefined : dictionary });
	}

	reset(): void {
		this.#engine = this.#create();
		this.#ended = false;
		this.#head = [];
	}

	write(input: Uint8Array, flush: number, emit: (bytes: Uint8Array) => void): void {
		try {
			if (this.#compressing) {
				emit(new Uint8Array(this.#engine.compress(input)));
				if (flush !== Z_NO_FLUSH) emit(new Uint8Array(this.#engine.flush(flush)));
				return;
			}
			this.#inflate(input, flush, emit);
		} catch (e) {
			if (e instanceof zlibpy.error) throw fromPythonError(e);
			throw e;
		}
	}

	#inflate(input: Uint8Array, flush: number, emit: (bytes: Uint8Array) => void): void {
		for (let i = 0; this.#head.length < 2 && i < input.length; i++) this.#head.push(input[i]);
		const { mode } = this.params;
		const gzip = mode === GUNZIP || (mode === UNZIP && this.#head[0] === 0x1f && this.#head[1] === 0x8b);
		let data = input;
		for (;;) {
			if (this.#ended) {
				if (!gzip || data.length === 0 || data[0] === 0) break;
				this.#engine = this.#create();
				this.#ended = false;
			}
			emit(new Uint8Array(this.#engine.decompress(data)));
			if (!this.#engine.eof) break;
			this.#ended = true;
			data = new Uint8Array(this.#engine.unused_data);
		}
		if (flush === Z_FINISH && !this.#ended) throw engineError("unexpected end of file", Z_BUF_ERROR);
	}
}

/** `internal:brotli` decoder status: input exhausted before the end, and failed. */
const BROTLI_NEEDS_MORE_INPUT = 0;
const BROTLI_FAILED = 3;

/**
 * libbrotli: the flush kind is the encoder operation; a decoder failure is Node's
 * "Decompression failed" with `code` `ERR_` + libbrotli's error name, and the finishing
 * flush of a truncated stream is "unexpected end of file".
 */
class BrotliEngine implements Engine {
	#handle: Dynamic;

	constructor(readonly params: BrotliParams) {
		this.#handle = this.#create();
	}

	#create(): Dynamic {
		const encoding = this.params.mode === BROTLI_ENCODE;
		const handle = encoding ? brotli.createEncoder() : brotli.createDecoder();
		for (const [key, value] of this.params.settings) {
			const accepted = encoding ? brotli.setEncoderParameter(handle, key, value) : brotli.setDecoderParameter(handle, key, value);
			if (!accepted) throw codedError("ERR_ZLIB_INITIALIZATION_FAILED", "Initialization failed");
		}
		return handle;
	}

	reset(): void {
		this.#handle = this.#create();
	}

	write(input: Uint8Array, flush: number, emit: (bytes: Uint8Array) => void): void {
		if (this.params.mode === BROTLI_ENCODE) {
			emit(brotli.encode(this.#handle, input, flush));
			return;
		}
		emit(brotli.decode(this.#handle, input));
		const status = brotli.decoderStatus(this.#handle);
		if (status === BROTLI_FAILED) {
			const name = String(brotli.decoderError(this.#handle));
			const err: Dynamic = new Error("Decompression failed");
			err.errno = (constants as Record<string, number>)[`BROTLI_DECODER${name}`] ?? 0;
			err.code = `ERR_${name}`;
			throw err;
		}
		if (flush === BROTLI_OPERATION_FINISH && status === BROTLI_NEEDS_MORE_INPUT) {
			throw engineError("unexpected end of file", Z_BUF_ERROR);
		}
	}
}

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

function zlibRun(params: ZlibParams | ZstdParams | BrotliParams, input: Uint8Array): Buffer | Error {
	const { mode } = params;
	if ("zstdOptions" in params) {
		const chunks: Buffer[] = [];
		try { new ZstdCodec(params).push(input, true, bytes => chunks.push(bytes)); }
		catch (error) { return error instanceof Error ? error : new Error(String(error)); }
		return chunks.length === 1 ? chunks[0] : Buffer.concat(chunks);
	}
	if ("settings" in params) return brotliRun(params, input);
	return mode === DEFLATE || mode === DEFLATERAW || mode === GZIP ? compress(params, input) : decompress(params, input);
}

/** One Brotli pass over `input` under `finishFlush`, as Node's `processChunkSync`. */
function brotliRun(params: BrotliParams, input: Uint8Array): Buffer | Error {
	const chunks: Uint8Array[] = [];
	let total = 0;
	try {
		new BrotliEngine(params).write(input, params.finishFlush, bytes => {
			total += bytes.length;
			chunks.push(bytes);
		});
	} catch (error) {
		return error instanceof Error ? error : new Error(String(error));
	}
	if (total > params.maxOutputLength) return bufferTooLarge(params.maxOutputLength);
	return Buffer.concat(chunks, total);
}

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
for (const [key, value] of Object.entries(constants)) {
	if (key.startsWith("BROTLI")) continue;
	Object.defineProperty(zlib, key, { value, enumerable: false, writable: false });
}

export default zlib;
