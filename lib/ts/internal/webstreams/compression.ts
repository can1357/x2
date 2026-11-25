// internal:webstreams/compression — `CompressionStream` and `DecompressionStream` with Bun's
// formats: `gzip`, `deflate` and `deflate-raw` over zlib, `brotli` over libbrotli
// (`internal:brotli`) and `zstd` over libzstd (`_zstd`). Decoding follows Bun's coder
// (src/runtime/webcore/CompressionStreamCoder.rs): gzip accepts concatenated members, zstd
// concatenated frames, anything else after the end is trailing junk, and an incomplete input
// is "unexpected end of file".

import { codedError } from "internal:errors";
import * as brotli from "internal:brotli";
import * as builtins from "py:builtins";
import {
	type TransformControllerInternal,
	type TransformStreamInternal,
	createTransformStream,
	transformControllerEnqueue,
} from "internal:webstreams/transform";
import { bufferSourceError } from "internal:webstreams/encoding";
import { type Dynamic, defineInspect, invalidThis, isAnyArrayBuffer, utf8, viewBytes, webidl } from "internal:webstreams/util";

export type Format = "deflate" | "deflate-raw" | "gzip" | "brotli" | "zstd";

/** Turns input bytes into output chunks; `finish` flushes the end of the stream. */
interface Coder {
	push(input: Uint8Array): Uint8Array | null;
	finish(): Uint8Array | null;
}

function readFormat(format: unknown): Format {
	const text = format === undefined ? undefined : String(format);
	if (text === "deflate" || text === "deflate-raw" || text === "gzip" || text === "brotli" || text === "zstd") return text;
	const shown = format === undefined ? "undefined" : `'${text}'`;
	throw codedError("ERR_INVALID_ARG_VALUE", `The argument 'format' must be one of: deflate, deflate-raw, gzip, brotli, zstd. Received ${shown}`, TypeError);
}

function windowBits(format: Format): number {
	return format === "gzip" ? 31 : format === "deflate" ? 15 : -15;
}

function message(text: string): TypeError {
	return new TypeError(text);
}

function trailingJunk(): Error {
	return codedError("ERR_TRAILING_JUNK_AFTER_STREAM_END", "Trailing junk found after the end of the compressed stream", TypeError);
}

/** A Python `bytes` result as a `Uint8Array`, or `null` when empty. */
function fromPython(bytes: Dynamic): Uint8Array | null {
	const out = new Uint8Array(bytes);
	return out.length === 0 ? null : out;
}

function joinOutputs(a: Uint8Array | null, b: Uint8Array | null): Uint8Array | null {
	if (a === null) return b;
	if (b === null) return a;
	const out = new Uint8Array(a.length + b.length);
	out.set(a);
	out.set(b, a.length);
	return out;
}

function deflateCoder(format: Format): Coder {
	const compressor = builtins.__import__("zlib").compressobj(-1, 8, windowBits(format));
	return {
		push: (input) => fromPython(compressor.compress(input)),
		finish: () => fromPython(compressor.flush()),
	};
}

function inflateCoder(format: Format): Coder {
	const gzip = format === "gzip";
	const zlibpy = builtins.__import__("zlib");
	let decompressor: Dynamic = zlibpy.decompressobj(windowBits(format));
	let ended = false;
	const run = (input: Uint8Array): Uint8Array | null => {
		let out: Uint8Array | null = null;
		let rest: Uint8Array = input;
		for (;;) {
			if (ended) {
				if (rest.length === 0) return out;
				if (!gzip) throw trailingJunk();
				decompressor = zlibpy.decompressobj(windowBits(format));
				ended = false;
			}
			let produced: Dynamic;
			try {
				produced = decompressor.decompress(rest);
			} catch {
				throw message("inflate failed");
			}
			out = joinOutputs(out, fromPython(produced));
			if (!decompressor.eof) return out;
			ended = true;
			rest = new Uint8Array(decompressor.unused_data);
		}
	};
	return {
		push: run,
		finish: () => {
			if (!ended) throw message("unexpected end of file");
			return null;
		},
	};
}

const ZSTD_MAGIC = [0x28, 0xb5, 0x2f, 0xfd];

/** Whether `head` (1 to 4 bytes) starts a zstd frame or a skippable frame. */
function isZstdFramePrefix(head: Uint8Array): boolean {
	let frame = true;
	for (let i = 0; i < head.length; i++) if (head[i] !== ZSTD_MAGIC[i]) frame = false;
	if (frame) return true;
	if ((head[0] & 0xf0) !== 0x50) return false;
	const skippable = [0x2a, 0x4d, 0x18];
	for (let i = 1; i < head.length; i++) if (head[i] !== skippable[i - 1]) return false;
	return true;
}

/** Python's `_zstd`, imported on first use (builds without libzstd lack it). */
function zstdModule(): Dynamic {
	return builtins.__import__("_zstd");
}

function zstdEncoder(): Coder {
	const compressor = new (zstdModule().ZstdCompressor)();
	return {
		push: (input) => fromPython(compressor.compress(input)),
		finish: () => fromPython(compressor.flush()),
	};
}

function zstdDecoder(): Coder {
	const zstd = zstdModule();
	let decompressor: Dynamic = new zstd.ZstdDecompressor();
	let started = false;
	let ended = false;
	let head = new Uint8Array(0);
	const run = (input: Uint8Array): Uint8Array | null => {
		let rest = input;
		if (head.length > 0) {
			const joined = new Uint8Array(head.length + input.length);
			joined.set(head);
			joined.set(input, head.length);
			rest = joined;
			head = new Uint8Array(0);
		}
		let out: Uint8Array | null = null;
		for (;;) {
			if (ended) {
				if (rest.length === 0) return out;
				const prefix = rest.subarray(0, Math.min(rest.length, 4));
				if (!isZstdFramePrefix(prefix)) throw trailingJunk();
				if (prefix.length < 4) {
					head = prefix.slice();
					return out;
				}
				decompressor = new zstd.ZstdDecompressor();
				ended = false;
			}
			if (rest.length === 0) return out;
			started = true;
			let produced: Dynamic;
			try {
				produced = decompressor.decompress(rest);
			} catch {
				throw message("zstd decode failed");
			}
			out = joinOutputs(out, fromPython(produced));
			if (!decompressor.eof) return out;
			ended = true;
			rest = new Uint8Array(decompressor.unused_data);
		}
	};
	return {
		push: run,
		finish: () => {
			if (head.length > 0) throw trailingJunk();
			if (!ended || !started) throw message("unexpected end of file");
			return null;
		},
	};
}

/** libbrotli's encoder operations (`BrotliEncoderOperation`). */
const BROTLI_PROCESS = 0;
const BROTLI_FINISH = 2;

/** `internal:brotli` decoder states. */
const BROTLI_NEEDS_MORE_INPUT = 0;
const BROTLI_DONE = 1;
const BROTLI_TRAILING = 2;
const BROTLI_ERROR = 3;

function brotliEncoder(): Coder {
	const encoder = brotli.createEncoder();
	return {
		push: (input) => {
			const out: Uint8Array = brotli.encode(encoder, input, BROTLI_PROCESS);
			return out.length === 0 ? null : out;
		},
		finish: () => {
			const out: Uint8Array = brotli.encode(encoder, new Uint8Array(0), BROTLI_FINISH);
			return out.length === 0 ? null : out;
		},
	};
}

function brotliDecoder(): Coder {
	const decoder = brotli.createDecoder();
	const check = (): void => {
		const status = brotli.decoderStatus(decoder);
		if (status === BROTLI_TRAILING) throw trailingJunk();
		if (status === BROTLI_ERROR) {
			const detail: string = brotli.decoderError(decoder);
			const error = codedError(`ERR_${detail}`, "brotli decode failed", TypeError) as Dynamic;
			const cause = new Error(detail) as Dynamic;
			cause.code = `ERR_${detail}`;
			error.cause = cause;
			throw error;
		}
	};
	return {
		push: (input) => {
			if (brotli.decoderStatus(decoder) === BROTLI_DONE) {
				if (input.length > 0) throw trailingJunk();
				return null;
			}
			const out: Uint8Array = brotli.decode(decoder, input);
			check();
			return out.length === 0 ? null : out;
		},
		finish: () => {
			if (brotli.decoderStatus(decoder) === BROTLI_NEEDS_MORE_INPUT) throw message("unexpected end of file");
			return null;
		},
	};
}

function createCoder(format: Format, decompress: boolean): Coder {
	if (format === "brotli") return decompress ? brotliDecoder() : brotliEncoder();
	if (format === "zstd") return decompress ? zstdDecoder() : zstdEncoder();
	return decompress ? inflateCoder(format) : deflateCoder(format);
}

/** Decode a complete fetch body with the same native decoder and end checks as the stream. */
export function decompressBytes(format: Format, bytes: Uint8Array): Uint8Array {
	const decoder = createCoder(format, true);
	const output = decoder.push(bytes);
	return joinOutputs(output, decoder.finish()) ?? new Uint8Array(0);
}

/** The bytes of a written chunk: buffer sources as they are, strings as UTF-8. */
function chunkBytes(chunk: unknown): Uint8Array {
	if (ArrayBuffer.isView(chunk) || isAnyArrayBuffer(chunk)) return viewBytes(chunk);
	if (typeof chunk === "string") return utf8(chunk);
	throw bufferSourceError(chunk);
}

function codingTransform(format: Format, decompress: boolean): TransformStreamInternal {
	const coder = createCoder(format, decompress);
	return createTransformStream(
		(chunk, controller: TransformControllerInternal) => {
			const out = coder.push(chunkBytes(chunk));
			if (out !== null) transformControllerEnqueue(controller, out);
		},
		(controller) => {
			const out = coder.finish();
			if (out !== null) transformControllerEnqueue(controller, out);
		},
	);
}

let compressionOf: (value: unknown) => TransformStreamInternal | undefined;
let decompressionOf: (value: unknown) => TransformStreamInternal | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

export class CompressionStream {
	#t: TransformStreamInternal;

	static {
		compressionOf = (value) => (isObject(value) && #t in value ? value.#t : undefined);
	}

	constructor(format: unknown) {
		this.#t = codingTransform(readFormat(format), false);
	}

	get readable(): Dynamic {
		const stream = compressionOf(this);
		if (stream === undefined) throw invalidThis("CompressionStream");
		return stream.readable.object;
	}

	get writable(): Dynamic {
		const stream = compressionOf(this);
		if (stream === undefined) throw invalidThis("CompressionStream");
		return stream.writable.object;
	}
}

export class DecompressionStream {
	#t: TransformStreamInternal;

	static {
		decompressionOf = (value) => (isObject(value) && #t in value ? value.#t : undefined);
	}

	constructor(format: unknown) {
		this.#t = codingTransform(readFormat(format), true);
	}

	get readable(): Dynamic {
		const stream = decompressionOf(this);
		if (stream === undefined) throw invalidThis("DecompressionStream");
		return stream.readable.object;
	}

	get writable(): Dynamic {
		const stream = decompressionOf(this);
		if (stream === undefined) throw invalidThis("DecompressionStream");
		return stream.writable.object;
	}
}

webidl(CompressionStream, "CompressionStream", ["readable", "writable"]);
webidl(DecompressionStream, "DecompressionStream", ["readable", "writable"]);

defineInspect(CompressionStream, (self) => {
	const stream = compressionOf(self);
	return stream === undefined ? {} : { readable: stream.readable.object, writable: stream.writable.object };
});
defineInspect(DecompressionStream, (self) => {
	const stream = decompressionOf(self);
	return stream === undefined ? {} : { readable: stream.readable.object, writable: stream.writable.object };
});
