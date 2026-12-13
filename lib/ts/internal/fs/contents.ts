// internal:fs/contents — the whole-file functions' cases the natives of internal:node/fs hand
// over, as Node v26's lib/fs.js and lib/internal/fs/promises.js run them: an AbortSignal
// (checked before and after the native job, and between an iterable's chunks), `readFile`'s
// `buffer` option, and the async iterables `fsPromises.writeFile` writes.

import { Buffer } from "node:buffer";
import { AbortError, invalidArgType, invalidArgValue } from "internal:errors";
import { optionsOf } from "internal:fs/args";
import * as io from "internal:fs/fd";
import * as natives from "internal:node/fs";
import { nextTick } from "internal:loop";
import { validateAbortSignal } from "internal:validators";

// biome-ignore lint/suspicious/noExplicitAny: Node's overloaded arguments
type Dynamic = any;

function abortError(signal: AbortSignal): Error {
	return new AbortError(undefined, { cause: signal.reason });
}

function checkAborted(signal?: AbortSignal): void {
	if (signal?.aborted) throw abortError(signal);
}

/** `options` without the parts handled here, for the native job. */
function plain(options: Dynamic): Dynamic {
	return { ...options, signal: undefined, buffer: undefined };
}

function isCustomIterable(data: Dynamic): boolean {
	return data != null && typeof data !== "string" && !ArrayBuffer.isView(data)
		&& (typeof data[Symbol.iterator] === "function" || typeof data[Symbol.asyncIterator] === "function");
}

/** `validateReadFileBufferOptions`. */
function checkBufferOption(buffer: Dynamic): void {
	if (buffer !== undefined && typeof buffer !== "function" && !ArrayBuffer.isView(buffer)) {
		throw invalidArgType("options.buffer", ["Buffer", "TypedArray", "DataView", "Function"], buffer);
	}
}

/** `getReadFileBuffer(options, size)`: the caller's buffer (or what its function returns for the size). */
function userBuffer(options: Dynamic, size: number): Buffer {
	let buffer = options.buffer;
	if (typeof buffer === "function") {
		buffer = options.buffer(size);
		if (!ArrayBuffer.isView(buffer)) throw invalidArgType("options.buffer()", ["Buffer", "TypedArray", "DataView"], buffer);
	}
	if (!Buffer.isBuffer(buffer)) buffer = Buffer.from(buffer.buffer, buffer.byteOffset, buffer.byteLength);
	if (size > buffer.byteLength) throw invalidArgValue(byteLengthName(options), buffer.byteLength, `is smaller than the file size of ${size} bytes`);
	return buffer;
}

function byteLengthName(options: Dynamic): string {
	return typeof options.buffer === "function" ? "options.buffer().byteLength" : "options.buffer.byteLength";
}

/** The contents read into the caller's buffer: its filled part, or that part as a string. */
function intoUserBuffer(target: Buffer, bytes: Uint8Array, options: Dynamic): Buffer | string {
	if (bytes.byteLength > target.byteLength) throw invalidArgValue(byteLengthName(options), target.byteLength, "is too small to contain the entire file");
	target.set(bytes);
	const result = target.subarray(0, bytes.byteLength);
	return options.encoding ? result.toString(options.encoding) : result;
}

function readFd(fd: number): Promise<Buffer> {
	const { promise, resolve, reject } = Promise.withResolvers<Buffer>();
	natives.readFile(fd, (error: unknown, data: Buffer) => (error ? reject(error) : resolve(data)));
	return promise;
}

/** `fs.readFileSync(file, { buffer })`. */
export function readFileSync(file: Dynamic, options: Dynamic): Buffer | string {
	const opts = optionsOf(options, { flag: "r" });
	checkBufferOption(opts.buffer);
	const own = typeof file !== "number";
	const fd = own ? natives.openSync(file, opts.flag || "r", 0o666) : file;
	try {
		const stats = natives.fstatSync(fd);
		const target = userBuffer(opts, stats.isFile() ? stats.size : 0);
		return intoUserBuffer(target, natives.readFileSync(fd), opts);
	} finally {
		if (own) natives.closeSync(fd);
	}
}

/** `fs.readFile(file, options, callback)` with a signal or a buffer. */
export function readFile(file: Dynamic, options: Dynamic, callback: Dynamic): void {
	const opts = optionsOf(options, { flag: "r" });
	checkBufferOption(opts.buffer);
	const signal = opts.signal;
	const fd = typeof file === "number";
	if (signal?.aborted) {
		const error = abortError(signal);
		if (fd) nextTick(callback, error);
		else callback(error);
		return;
	}
	const done = (error: unknown, data?: Dynamic) => {
		if (!error && signal?.aborted) callback(abortError(signal));
		else if (error) callback(error);
		else callback(null, data);
	};
	if (opts.buffer === undefined) {
		natives.readFile(file, plain(opts), done);
		return;
	}
	readWithBuffer(file, opts, fd).then((data) => nextTick(done, null, data), (error) => nextTick(done, error));
}

/** Reads `file` (a path, a descriptor or a `FileHandle`) into `options.buffer`. */
async function readWithBuffer(file: Dynamic, opts: Dynamic, descriptor: boolean): Promise<Buffer | string> {
	const handle = natives.isFileHandle(file);
	const fd = descriptor ? file : handle ? file.fd : await natives.openPromise(file, opts.flag || "r", 0o666);
	try {
		const stats = await natives.fstatPromise(fd);
		const target = userBuffer(opts, stats.isFile() ? stats.size : 0);
		checkAborted(opts.signal);
		return intoUserBuffer(target, await readFd(fd), opts);
	} finally {
		if (!descriptor && !handle) await natives.closePromise(fd);
	}
}

/** `fsPromises.readFile(file, options)` with a signal or a buffer. */
export async function readFilePromise(file: Dynamic, options: Dynamic): Promise<Buffer | string> {
	const opts = optionsOf(options, { flag: "r" });
	checkBufferOption(opts.buffer);
	if (natives.isFileHandle(file)) return readHandle(file, opts);
	checkAborted(opts.signal);
	const result = opts.buffer === undefined ? await natives.readFilePromise(file, plain(opts)) : await readWithBuffer(file, opts, false);
	checkAborted(opts.signal);
	return result;
}

/** `readFileHandle(filehandle, options)`: from the handle's position. */
async function readHandle(handle: Dynamic, opts: Dynamic): Promise<Buffer | string> {
	checkAborted(opts.signal);
	const result = opts.buffer === undefined ? await natives.readFilePromise(handle, plain(opts)) : await readWithBuffer(handle, opts, false);
	checkAborted(opts.signal);
	return result;
}

/** `filehandle.readFile(options)` with a signal or a buffer, under the handle's reference. */
export function readFileHandle(handle: Dynamic, options: Dynamic): Promise<Buffer | string> {
	const opts = optionsOf(options, { flag: "r" });
	checkBufferOption(opts.buffer);
	return readHandle(handle, opts);
}

/** `fs.writeFile(file, data, options, callback)` (or `appendFile`, `flag` `"a"`) with a signal. */
export function writeFile(file: Dynamic, data: Dynamic, options: Dynamic, callback: Dynamic, flag: string): void {
	const opts = optionsOf(options, { encoding: "utf8", mode: 0o666, flag });
	const signal = opts.signal;
	if (signal?.aborted) {
		callback(abortError(signal));
		return;
	}
	natives.writeFile(file, data, { ...plain(opts), flag: opts.flag || flag }, (error: unknown) => {
		callback(!error && signal?.aborted ? abortError(signal) : error ?? null);
	});
}

/** Bytes of one chunk of an iterable. */
function chunkBytes(chunk: Dynamic, encoding: Dynamic): Uint8Array {
	return ArrayBuffer.isView(chunk) ? chunk as Uint8Array : Buffer.from(chunk, encoding || "utf8");
}

/** Writes all of `bytes` to the descriptor `fd`. */
function writeAll(fd: number, bytes: Uint8Array): Promise<void> {
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	natives.writeFile(fd, bytes, (error: unknown) => (error ? reject(error) : resolve()));
	return promise;
}

/** `writeFileHandle`: the data or each chunk of an iterable, from the handle's position. */
async function writeHandle(handle: Dynamic, data: Dynamic, signal: AbortSignal | undefined, encoding: Dynamic): Promise<void> {
	checkAborted(signal);
	if (!isCustomIterable(data)) {
		await natives.writeFilePromise(handle, data);
		return;
	}
	for await (const chunk of data) {
		checkAborted(signal);
		await natives.writeFilePromise(handle, chunkBytes(chunk, encoding));
		checkAborted(signal);
	}
}

/**
 * `fsPromises.writeFile(file, data, options)` (or `appendFile`, `flag` `"a"`) with a
 * signal or an iterable, and its errors for other data.
 */
export async function writeFilePromise(file: Dynamic, data: Dynamic, options: Dynamic, flag: string): Promise<void> {
	const opts = optionsOf(options, { encoding: "utf8", mode: 0o666, flag, flush: false });
	if (!ArrayBuffer.isView(data) && !isCustomIterable(data)) {
		if (typeof data !== "string") throw invalidArgType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
		data = Buffer.from(data, opts.encoding || "utf8");
	}
	validateAbortSignal(opts.signal, "signal");
	if (natives.isFileHandle(file)) return writeHandle(file, data, opts.signal, opts.encoding);
	checkAborted(opts.signal);
	const native = { ...plain(opts), flag: opts.flag || flag };
	if (!isCustomIterable(data)) {
		await natives.writeFilePromise(file, data, native);
		checkAborted(opts.signal);
		return;
	}
	const fd = await natives.openPromise(file, native.flag, opts.mode);
	let failed = false;
	try {
		for await (const chunk of data) {
			checkAborted(opts.signal);
			await writeAll(fd, chunkBytes(chunk, opts.encoding));
			checkAborted(opts.signal);
		}
		if (opts.flush === true) await io.fsync(fd);
	} catch (error) {
		failed = true;
		await natives.closePromise(fd).catch(() => undefined);
		throw error;
	} finally {
		if (!failed) await natives.closePromise(fd);
	}
}
