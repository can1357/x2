// Bun FileHandle's stream:iter endpoints exchange batches of byte views. Only explicitly
// synchronous operations call the synchronous descriptor adapters.
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { validateAbortSignal, validateArray, validateBoolean, validateInteger, validateObject } from "internal:validators";

// biome-ignore lint/suspicious/noExplicitAny: polymorphic stream:iter chunks/transforms
type Dynamic = any;
interface Endpoint {
	lock(): void;
	unlock(): void;
	chunk(n: number, pos: number): Promise<Uint8Array>;
	readSync(buf: Uint8Array, pos: number): number;
	write(buf: Uint8Array, pos: number, signal?: AbortSignal): Promise<void>;
	writev(bufs: Uint8Array[], pos: number, signal?: AbortSignal): Promise<void>;
	writeSync(buf: Uint8Array, offset: number, pos: number): number;
	close(): Promise<void>;
	closeSync(): void;
}
function settings(options: Dynamic) {
	validateObject(options, "options");
	const {autoClose = false, start = -1, limit = -1, chunkSize = 131072} = options;
	validateBoolean(autoClose, "options.autoClose");
	if (start !== -1) validateInteger(start, "options.start", 0);
	if (limit !== -1) validateInteger(limit, "options.limit", 1);
	validateInteger(chunkSize, "options.chunkSize", 1, 0xffffffff);
	return {autoClose, start, limit, chunkSize};
}
function bytes(chunk: Dynamic): Uint8Array {
	if (chunk instanceof Uint8Array) return chunk;
	if (typeof chunk === "string") return Buffer.from(chunk);
	if (ArrayBuffer.isView(chunk)) return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
	if (chunk instanceof ArrayBuffer || chunk instanceof SharedArrayBuffer) return new Uint8Array(chunk);
	throw invalidArgType("chunk", ["string", "ArrayBuffer", "ArrayBufferView"], chunk);
}
function scalar(value: Dynamic): boolean {
	return typeof value === "string" || ArrayBuffer.isView(value) || value instanceof ArrayBuffer || value instanceof SharedArrayBuffer;
}
function* batch(value: Dynamic): Generator<Uint8Array[]> {
	if (value === null) return;
	if (scalar(value)) { yield [bytes(value)]; return; }
	if (!value?.[Symbol.iterator]) throw invalidArgType("result", ["ArrayBufferView", "Iterable"], value);
	if (Array.isArray(value) && value.every(scalar)) { if (value.length) yield value.map(bytes); return; }
	for (const item of value) yield* batch(item);
}
async function* asyncBatch(value: Dynamic): AsyncGenerator<Uint8Array[]> {
	value = await value;
	if (value?.[Symbol.asyncIterator]) {
		for await (const item of value) yield* asyncBatch(item);
	} else yield* batch(value);
}
function* syncStage(source: Iterable<Dynamic>, transform: Dynamic): Generator<Uint8Array[]> {
	function* input() { yield* source; yield null; }
	if (typeof transform === "function") {
		for (const chunk of input()) yield* batch(transform(chunk));
	} else {
		for (const result of transform.transform(input())) yield* batch(result);
	}
}
async function* asyncStage(source: AsyncIterable<Dynamic>, transform: Dynamic, signal?: AbortSignal): AsyncGenerator<Uint8Array[]> {
	async function* input() { yield* source; yield null; }
	if (typeof transform === "function") {
		for await (const chunk of input()) yield* asyncBatch(transform(chunk, {signal}));
	} else {
		for await (const result of transform.transform(input(), {signal})) yield* asyncBatch(result);
	}
}
export function pullSource(handle: Endpoint, args: Dynamic[], sync: boolean): Dynamic {
	const last = args[args.length - 1];
	const options = last && typeof last === "object" && !last.transform ? args.pop() : {};
	const {autoClose, start, limit, chunkSize} = settings(options);
	const signal = options.signal;
	if (signal !== undefined) validateAbortSignal(signal, "options.signal");
	for (const transform of args) {
		if (typeof transform !== "function" && typeof transform?.transform !== "function") throw invalidArgType("transform", "Function", transform);
	}
	// A pre-aborted source rejects its first next() without locking the handle.
	const locked = !signal?.aborted;
	if (locked) handle.lock();
	let pos = start, remaining = limit;
	function advanced(n: number): void {
		if (pos >= 0) pos += n;
		if (remaining >= 0) remaining -= n;
	}
	if (sync) {
		function* source(): Generator<Uint8Array[]> {
			try {
				while (remaining !== 0) {
					signal?.throwIfAborted();
					const n = remaining < 0 ? chunkSize : Math.min(chunkSize, remaining);
					const buf = Buffer.allocUnsafe(n);
					const count = handle.readSync(buf, pos);
					if (!count) return;
					advanced(count);
					yield [count === n ? buf : buf.subarray(0, count)];
				}
			} finally { if (locked) handle.unlock(); if (autoClose) handle.closeSync(); }
		}
		let result = source();
		for (const transform of args) result = syncStage(result, transform);
		return result;
	}
	async function* source(): AsyncGenerator<Uint8Array[]> {
		try {
			while (remaining !== 0) {
				signal?.throwIfAborted();
				const n = remaining < 0 ? chunkSize : Math.min(chunkSize, remaining);
				const chunk = await handle.chunk(n, pos);
				if (!chunk.byteLength) return;
				advanced(chunk.byteLength);
				yield [Buffer.from(chunk.buffer, chunk.byteOffset, chunk.byteLength)];
			}
		} finally { if (locked) handle.unlock(); if (autoClose) await handle.close(); }
	}
	let result = source();
	for (const transform of args) result = asyncStage(result, transform, signal);
	return result;
}

/** Synchronous probes never compete with a pending asynchronous write. end() drains admitted
 * writes, whereas fail() rejects new writes immediately and defers teardown until safe. */
export function makeWriter(handle: Endpoint, options: Dynamic): Dynamic {
	const {autoClose, start, limit, chunkSize} = settings(options);
	handle.lock();
	let pos = start, remaining = limit, total = 0, pending = 0, closed = false;
	let error: Dynamic, finish: Promise<number> | undefined, drain: (() => void) | undefined;
	function signalOf(options: Dynamic): AbortSignal | undefined {
		validateObject(options, "options");
		const signal = options.signal;
		if (signal !== undefined) { validateAbortSignal(signal, "options.signal"); signal.throwIfAborted(); }
		return signal;
	}
	function chunks(data: Dynamic, vector: boolean): Uint8Array[] {
		if (!vector) return [bytes(data)];
		validateArray(data, "chunks");
		return data.map(bytes);
	}
	async function write(data: Dynamic, vector: boolean, opts: Dynamic): Promise<void> {
		if (error) throw error;
		if (closed) throw codedError("ERR_INVALID_STATE", "Invalid state: The writer is closed");
		const signal = signalOf(opts);
		const buffers = chunks(data, vector);
		let size = 0; for (const buf of buffers) size += buf.byteLength;
		if (remaining >= 0 && size > remaining) throw outOfRange(vector ? "writev" : "write", `<= ${remaining} bytes`, size);
		const at = pos;
		if (pos >= 0) pos += size;
		if (remaining >= 0) remaining -= size;
		pending++;
		try {
			if (vector) await handle.writev(buffers, at, signal);
			else await handle.write(buffers[0], at, signal);
			total += size;
		} catch (e) { error = e; throw e; }
		finally { if (--pending === 0) drain?.(); }
	}
	function writeSync(data: Dynamic, vector: boolean): boolean {
		if (error || closed || pending) return false;
		const buffers = chunks(data, vector);
		let size = 0; for (const buf of buffers) size += buf.byteLength;
		if (size > chunkSize || (remaining >= 0 && size > remaining)) return false;
		for (const buf of buffers) {
			for (let offset = 0; offset < buf.byteLength;) {
				const n = handle.writeSync(buf, offset, pos);
				if (!n) throw codedError("EIO", "write made no progress");
				offset += n; total += n;
				if (pos >= 0) pos += n;
				if (remaining >= 0) remaining -= n;
			}
		}
		return true;
	}
	async function cleanup(): Promise<number> {
		closed = true;
		if (pending) {
			const gate = Promise.withResolvers<void>(); drain = gate.resolve;
			await gate.promise; drain = undefined;
		}
		handle.unlock();
		if (autoClose) await handle.close();
		return total;
	}
	function fail(reason?: unknown): void {
		if (closed) return;
		error = reason ?? codedError("ERR_INVALID_STATE", "Failed");
		finish = cleanup();
	}
	return {
		write: (data: Dynamic, opts = {}) => write(data, false, opts),
		writev: (data: Dynamic, opts = {}) => write(data, true, opts),
		writeSync: (data: Dynamic) => writeSync(data, false), writevSync: (data: Dynamic) => writeSync(data, true),
		async end(opts = {}) {
			if (error) throw error;
			if (finish) return finish;
			if (closed) return total;
			signalOf(opts); finish = cleanup(); return finish;
		},
		endSync() {
			if (error || pending) return -1;
			if (!closed) { closed = true; handle.unlock(); if (autoClose) handle.closeSync(); }
			return total;
		},
		fail,
		async [Symbol.asyncDispose]() { if (!closed) fail(); await finish; },
		[Symbol.dispose]() { fail(); },
	};
}
