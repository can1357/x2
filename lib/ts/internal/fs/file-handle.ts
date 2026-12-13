// FileHandle is a native open class (internal:node/fs, ADR 0200). This module holds what it
// hands over: the argument forms built from promises and async iterables, `readLines`, the
// node:fs streams over a handle, `readableWebStream`, and the stream:iter `pull`/`pullSync`/
// `writer` endpoints. Each operation holds a reference on the handle while it runs, as Node's
// `fsCall` does: `borrowFile` checks the handle is open (`EBADF` otherwise) and passes its
// descriptor's owner, whose jobs keep the descriptor alive; the last release after `close`
// closes it.
import type { Interface } from "node:readline";
import { codedError } from "internal:errors";
import {
	FileHandle, borrowFileHandle, closeFileHandleSync, lockFileHandle, refFileHandle, unlockFileHandle, unrefFileHandle,
} from "internal:node/fs";
import { readFileHandle, writeFilePromise } from "internal:fs/contents";
import { validateBoolean, validateObject } from "internal:validators";
import * as io from "internal:fs/fd";
import { importLibrary } from "internal:py";

// biome-ignore lint/suspicious/noExplicitAny: JS overloads and native Node streams
type Dynamic = any;

export { FileHandle };

/** Opaque native descriptor owner; a job submitted with it holds its own lease. */
export interface FileOwner { readonly fileOwner: true; }

// `readLines` and the iteration helpers load their modules on first use, keeping `node:fs`'s
// load small.
const handleIter = (): Dynamic => importLibrary("internal:fs/handle-iter");
const fsStreams = (): Dynamic => importLibrary("node:fs");

/** Shared write loop for a stream chunk: a successful short write isn't a finished chunk. */
export async function writeFully(fd: number | FileOwner, bytes: Uint8Array, position: number, signal?: AbortSignal): Promise<void> {
	let offset = 0;
	while (offset < bytes.byteLength) {
		signal?.throwIfAborted();
		const count = await io.write(fd, bytes, offset, bytes.byteLength - offset, position < 0 ? -1 : position + offset);
		if (count === 0) throw codedError("EIO", "write made no progress");
		offset += count;
	}
}

export async function writeVectorFully(fd: number | FileOwner, buffers: Uint8Array[], position: number, signal?: AbortSignal): Promise<void> {
	signal?.throwIfAborted();
	const {bytesWritten} = await io.writev(fd, buffers, position);
	let skip = bytesWritten;
	if (position >= 0) position += skip;
	for (const buf of buffers) {
		if (skip >= buf.byteLength) { skip -= buf.byteLength; continue; }
		const rest = skip === 0 ? buf : buf.subarray(skip);
		skip = 0;
		await writeFully(fd, rest, position, signal);
		if (position >= 0) position += rest.byteLength;
	}
}

/**
 * Node's `fsCall(fn, handle, ...args)`: `fn(owner, ...args)` while the handle is referenced;
 * `EBADF` (named `op`) once it is closed.
 */
export async function borrowFile<T>(file: FileHandle, op: string, fn: (fd: FileOwner, ...args: Dynamic[]) => Promise<T>, ...args: Dynamic[]): Promise<T> {
	const owner = borrowFileHandle(file, op);
	try {
		return await fn(owner, ...args);
	} finally {
		unrefFileHandle(file);
	}
}

/** A stream's hold on its handle from construction to destroy (Node's `kRef` in `importFd`): the descriptor. */
export const reserveStream: (file: FileHandle) => number = refFileHandle;
/** Ends a stream's hold (`kUnref`). */
export const releaseStream: (file: FileHandle) => void = unrefFileHandle;

/** `filehandle.readFile(options)` with a signal or a buffer. */
export function readFile(file: FileHandle, options: Dynamic): Promise<Dynamic> {
	return borrowFile(file, "readFile", () => readFileHandle(file, options));
}

/** `filehandle.writeFile`/`appendFile(data, options)` with a signal or an iterable. */
export function writeFile(file: FileHandle, data: Dynamic, options: Dynamic, append: boolean): Promise<void> {
	return borrowFile(file, "writeFile", () => writeFilePromise(file, data, options, append ? "a" : "w"));
}

export function readLines(file: FileHandle, options?: Dynamic): Interface {
	const { Interface: Lines } = importLibrary("node:readline") as Dynamic;
	return new Lines({input: file.createReadStream(options), crlfDelay: Infinity});
}

export function createReadStream(file: FileHandle, options?: Dynamic): Dynamic {
	return new (fsStreams().ReadStream)(undefined, {...options, fd: file});
}

export function createWriteStream(file: FileHandle, options?: Dynamic): Dynamic {
	return new (fsStreams().WriteStream)(undefined, {...options, fd: file});
}

/**
 * `filehandle.readableWebStream(options)`: a byte stream of reads from the current position,
 * holding a reference on the handle until it ends, is cancelled, or the handle closes.
 */
export function readableWebStream(file: FileHandle, options: Dynamic = {}): ReadableStream<Uint8Array> {
	lockFileHandle(file);
	validateObject(options, "options");
	const {type = "bytes", autoClose = false} = options;
	validateBoolean(autoClose, "options.autoClose");
	if (type !== "bytes") {
		process.emitWarning('A non-"bytes" options.type has no effect. A byte-oriented steam is always created.', "ExperimentalWarning");
	}
	let controller: Dynamic, ended = false, released = false;
	const release = async () => {
		if (released) return;
		released = true;
		file.off("close", stop);
		unrefFileHandle(file);
		if (autoClose) await file.close();
	};
	const stop = () => {
		if (ended) return;
		ended = true;
		const request = controller.byobRequest;
		controller.close();
		request?.respond(0);
		void release();
	};
	const finish = async () => {
		ended = true;
		await release();
	};
	const readable: ReadableStream<Uint8Array> = new ReadableStream({
		type: "bytes",
		autoAllocateChunkSize: 16384,
		start(c: Dynamic) { controller = c; },
		async pull(c: Dynamic) {
			const request = c.byobRequest;
			try {
				const {bytesRead} = await file.read(request.view, 0, request.view.byteLength);
				if (ended) return;
				if (!bytesRead) c.close();
				request.respond(bytesRead);
				if (!bytesRead) await finish();
			} catch (error) {
				if (!ended) { await finish(); throw error; }
			}
		},
		cancel: finish,
	});
	refFileHandle(file);
	file.once("close", stop);
	return readable;
}

/** `fsCall`'s check and reference around a synchronous call on the handle's descriptor. */
function synchronously<T>(file: FileHandle, op: string, fn: () => T): T {
	borrowFileHandle(file, op);
	try {
		return fn();
	} finally {
		unrefFileHandle(file);
	}
}

function iterHooks(file: FileHandle) {
	const fd = file.fd;
	return {
		lock: () => { lockFileHandle(file, fd); },
		unlock: () => { unlockFileHandle(file); },
		chunk: (n: number, pos: number) => borrowFile(file, "read", io.chunk, n, pos),
		readSync: (buf: Uint8Array, pos: number) => synchronously(file, "read", () => fsStreams().readSync(file.fd, buf, 0, buf.byteLength, pos < 0 ? null : pos)),
		write: (buf: Uint8Array, pos: number, signal?: AbortSignal) => borrowFile(file, "write", writeFully, buf, pos, signal),
		writev: (bufs: Uint8Array[], pos: number, signal?: AbortSignal) => borrowFile(file, "writev", writeVectorFully, bufs, pos, signal),
		writeSync: (buf: Uint8Array, offset: number, pos: number) => synchronously(file, "write", () => fsStreams().writeSync(file.fd, buf, offset, buf.byteLength - offset, pos < 0 ? null : pos)),
		close: () => file.close(),
		closeSync: () => closeFileHandleSync(file),
	};
}

/** `filehandle.pull(...)` / `pullSync(...)`. */
export function pull(file: FileHandle, args: Dynamic[], sync: boolean): Dynamic {
	return handleIter().pullSource(iterHooks(file), args, sync);
}

/** `filehandle.writer(options)`. */
export function writer(file: FileHandle, options: Dynamic = {}): Dynamic {
	return handleIter().makeWriter(iterHooks(file), options);
}
