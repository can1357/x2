// Stateful compression transforms for stream/iter. A codec belongs to one iteration,
// not to the factory result: pipelines can be reused or consumed concurrently.
import { constants, deflateParams, ZlibEngine, EMPTY } from "internal:zlib/codec";
import { validateObject } from "internal:validators";
import { kValidatedTransform } from "internal:streams/iter/types";
import { submitWork } from "internal:worker-pool";

process.emitWarning("zlib/iter is an experimental feature and might change at any time", "ExperimentalWarning");

const { GZIP, GUNZIP, DEFLATE, INFLATE, Z_NO_FLUSH, Z_FINISH } = constants;
const BATCH_SIZE = 64 * 1024;
type Batch = Uint8Array[];
interface Options {
	chunkSize?: number;
	windowBits?: number;
	level?: number;
	memLevel?: number;
	strategy?: number;
	dictionary?: ArrayBuffer | SharedArrayBuffer | ArrayBufferView;
}

class Codec {
	readonly #engine: ZlibEngine;
	readonly #chunkSize: number;

	constructor(mode: number, options: Options) {
		// The iterator API uses different defaults than classic zlib streams.
		const { chunkSize = BATCH_SIZE, windowBits = 15, level = 4, memLevel = 9, strategy, dictionary } = options;
		const params = deflateParams({ chunkSize, windowBits, level, memLevel, strategy,
			dictionary: dictionary instanceof SharedArrayBuffer ? new Uint8Array(dictionary) : dictionary }, mode);
		this.#engine = new ZlibEngine(params);
		this.#chunkSize = Math.max(1, Math.trunc(params.chunkSize));
	}

	write(input: Batch | null): Batch {
		const output: Batch = [];
		const emit = (bytes: Uint8Array) => {
			if (bytes.byteLength <= this.#chunkSize) {
				if (bytes.byteLength) output.push(bytes);
				return;
			}
			for (let i = 0; i < bytes.byteLength; i += this.#chunkSize) output.push(bytes.subarray(i, i + this.#chunkSize));
		};
		if (input === null) this.#engine.write(EMPTY, Z_FINISH, emit);
		else for (const chunk of input) this.#engine.write(chunk, Z_NO_FLUSH, emit);
		return output;
	}
}

// Honor downstream backpressure without copying the codec's output buffers.
function* batches(output: Batch): Generator<Batch> {
	let start = 0, size = 0;
	for (let i = 0; i < output.length; i++) {
		size += output[i].byteLength;
		if (size >= BATCH_SIZE) {
			yield start === 0 && i + 1 === output.length ? output : output.slice(start, i + 1);
			start = i + 1; size = 0;
		}
	}
	if (start < output.length) yield start === 0 ? output : output.slice(start);
}

function syncTransform(mode: number, options: Options = {}) {
	validateObject(options, "options");
	return {
		*transform(source: Iterable<Batch | null>): Generator<Batch> {
			const codec = new Codec(mode, options);
			for (const batch of source) {
				yield* batches(codec.write(batch));
				if (batch === null) return;
			}
			yield* batches(codec.write(null));
		},
	};
}

function asyncTransform(mode: number, options: Options = {}) {
	validateObject(options, "options");
	return {
		[kValidatedTransform]: true,
		async *transform(source: AsyncIterable<Batch | null>, { signal }: { signal?: AbortSignal } = {}): AsyncGenerator<Batch> {
			signal?.throwIfAborted();
			const codec = new Codec(mode, options);
			for await (const batch of source) {
				signal?.throwIfAborted();
				const output = await submitWork(() => codec.write(batch));
				signal?.throwIfAborted();
				for (const group of batches(output)) yield group;
				if (batch === null) return;
			}
			signal?.throwIfAborted();
			const output = await submitWork(() => codec.write(null));
			signal?.throwIfAborted();
			for (const group of batches(output)) yield group;
		},
	};
}

export function compressGzip(options?: Options) { return asyncTransform(GZIP, options); }
export function compressGzipSync(options?: Options) { return syncTransform(GZIP, options); }
export function decompressGzip(options?: Options) { return asyncTransform(GUNZIP, options); }
export function decompressGzipSync(options?: Options) { return syncTransform(GUNZIP, options); }
export function compressDeflate(options?: Options) { return asyncTransform(DEFLATE, options); }
export function compressDeflateSync(options?: Options) { return syncTransform(DEFLATE, options); }
export function decompressDeflate(options?: Options) { return asyncTransform(INFLATE, options); }
export function decompressDeflateSync(options?: Options) { return syncTransform(INFLATE, options); }

export default { compressGzip, compressGzipSync, decompressGzip, decompressGzipSync,
	compressDeflate, compressDeflateSync, decompressDeflate, decompressDeflateSync };
