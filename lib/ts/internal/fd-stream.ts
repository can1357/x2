// internal:fd-stream — event-emitting readers and writers over raw file descriptors, for
// `child_process` pipes (and `process.stdin`) until `node:stream` exists.
//
// Blocking `read(2)`/`write(2)` calls run on one dedicated helper thread per stream
// (BlockingWorker), one call at a time; each call settles a promise from the helper thread
// (`internal:loop` posts foreign-thread settlements to the owner's host), so the event loop
// never blocks on a pipe. While a call is in flight and the stream is ref'd, a host work
// reference (`holdWork`) keeps the program alive, as libuv's active handles do.
// FdReadable follows `stream.Readable` (flowing `'data'`, paused `'readable'` + `read()`,
// `pipe()`, async iteration, `setEncoding` decoding across chunk boundaries); FdWritable
// follows `stream.Writable` (queued writes, callbacks after the bytes reached the
// descriptor, `'drain'` past the 16 KiB high-water mark, `end()` after the queue drained).

import * as builtins from "py:builtins";
import * as posix from "py:posix";
import * as thread from "py:_thread";
import * as codec from "internal:buffer";
import { holdWork, nextTick, releaseWork } from "internal:loop";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { codedError, invalidArgType, unknownEncoding, uvErrmapGet } from "internal:errors";
import { OSError } from "py:builtins";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (err?: Error | null) => void;

const CHUNK = 65536;
const HIGH_WATER_MARK = 65536;

/** Canonical Node encoding name, or `undefined` for an unknown one. */
export function normalizeEncoding(enc: unknown): string | undefined {
	if (enc === undefined || enc === null) return "utf8";
	switch (String(enc).toLowerCase()) {
		case "utf8":
		case "utf-8":
		case "":
			return "utf8";
		case "ucs2":
		case "ucs-2":
		case "utf16le":
		case "utf-16le":
			return "utf16le";
		case "latin1":
		case "binary":
			return "latin1";
		case "ascii":
			return "ascii";
		case "hex":
			return "hex";
		case "base64":
			return "base64";
		case "base64url":
			return "base64url";
		case "buffer":
			return "buffer";
	}
	return undefined;
}

/** Python `OSError` → Node's `${syscall} ${code}` error (`errnoException`); other values unchanged. */
export function errnoException(e: unknown, syscall: string): unknown {
	if (!(e instanceof OSError)) return e;
	const errnoValue: number = (e as Dynamic).errno;
	const [code] = uvErrmapGet(errnoValue);
	const err: Dynamic = new Error(`${syscall} ${code}`);
	err.errno = -errnoValue;
	err.code = code;
	err.syscall = syscall;
	return err;
}

/** Decodes a byte stream chunk by chunk, carrying incomplete characters to the next chunk. */
export class ChunkDecoder {
	encoding: string;
	#rest: Buffer | null = null;

	constructor(encoding: string) {
		this.encoding = encoding;
	}

	write(chunk: Buffer): string {
		let bytes = chunk;
		if (this.#rest !== null) {
			bytes = Buffer.concat([this.#rest, chunk]);
			this.#rest = null;
		}
		let complete = bytes.length;
		switch (this.encoding) {
			case "utf8":
				complete = codec.utf8CompleteLength(bytes, 0, bytes.length);
				break;
			case "utf16le":
				complete = bytes.length - (bytes.length % 2);
				break;
			case "base64":
			case "base64url":
				complete = bytes.length - (bytes.length % 3);
				break;
		}
		if (complete < bytes.length) this.#rest = Buffer.from(bytes.subarray(complete));
		return bytes.toString(this.encoding, 0, complete);
	}

	end(): string {
		const rest = this.#rest;
		this.#rest = null;
		return rest === null ? "" : rest.toString(this.encoding);
	}
}

/** Bytes of a `write()` chunk. */
export function chunkBytes(chunk: unknown, encoding: unknown, name = "chunk"): Uint8Array {
	if (typeof chunk === "string") {
		const enc = normalizeEncoding(encoding);
		if (enc === undefined || enc === "buffer") throw unknownEncoding(encoding);
		return Buffer.from(chunk, enc);
	}
	if (chunk instanceof Uint8Array) return chunk;
	if (ArrayBuffer.isView(chunk)) return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength);
	throw invalidArgType(name, ["string", "Buffer", "TypedArray", "DataView"], chunk);
}

/** `write(2)` until every byte of `bytes` is written. */
export function writeAll(fd: number, bytes: Uint8Array): void {
	let offset = 0;
	while (offset < bytes.length) offset += posix.write(fd, offset === 0 ? bytes : bytes.subarray(offset));
}

/** A host work reference held while the operation is active and ref'd (a libuv handle that is active and ref'd). */
export class LoopHold {
	#active = false;
	#refed = true;
	#held = false;

	setActive(active: boolean): void {
		this.#active = active;
		this.#sync();
	}

	ref(): void {
		this.#refed = true;
		this.#sync();
	}

	unref(): void {
		this.#refed = false;
		this.#sync();
	}

	hasRef(): boolean {
		return this.#refed;
	}

	#sync(): void {
		const want = this.#active && this.#refed;
		if (want === this.#held) return;
		this.#held = want;
		if (want) holdWork();
		else releaseWork();
	}
}

/** `[result, error]` of a call run on a BlockingWorker (error: the Python exception it raised). */
type Outcome = [Dynamic, Dynamic];

/** A dedicated helper thread running one blocking call at a time for its owner thread. */
export class BlockingWorker {
	readonly hold = new LoopHold();
	#lock: Dynamic = null;
	#call: (() => Dynamic) | null = null;
	#settle: ((outcome: Outcome) => void) | null = null;
	#started = false;
	#stopped = false;
	#busy = false;

	get busy(): boolean {
		return this.#busy;
	}

	get stopped(): boolean {
		return this.#stopped;
	}

	/** Runs `call` on the helper thread; one call at a time, never after `stop()`. */
	run(call: () => Dynamic): Promise<Outcome> {
		const { promise, resolve } = Promise.withResolvers<Outcome>();
		this.#call = call;
		this.#settle = resolve;
		this.#busy = true;
		this.hold.setActive(true);
		if (this.#lock === null) {
			this.#lock = thread.allocate_lock();
			this.#lock.acquire();
		}
		if (!this.#started) {
			this.#started = true;
			const lock = this.#lock;
			const helper = () => {
				for (;;) {
					lock.acquire();
					const settle = this.#settle;
					const task = this.#call;
					if (settle === null || task === null) return;
					let value: Dynamic = null;
					let error: Dynamic = null;
					try {
						value = task();
					} catch (e) {
						error = e;
					}
					settle([value, error]);
				}
			};
			thread.start_new_thread(helper, builtins.tuple([]));
		}
		this.#lock.release();
		return promise.then((outcome) => {
			this.#busy = false;
			this.hold.setActive(false);
			if (this.#stopped) this.#lock.release();
			return outcome;
		});
	}

	/** Lets the helper thread exit now, or once the call in flight returns. */
	stop(): void {
		if (this.#stopped) return;
		this.#stopped = true;
		this.#call = null;
		this.#settle = null;
		this.hold.setActive(false);
		if (this.#started && !this.#busy) this.#lock.release();
	}
}

/** A readable side of a pipe or terminal: `stream.Readable`'s flowing and paused modes. */
export class FdReadable extends EventEmitter {
	fd: number;
	readable = true;
	readableEnded = false;
	destroyed = false;
	closed = false;
	readableFlowing: boolean | null = null;
	#autoClose: boolean;
	#decoder: ChunkDecoder | null = null;
	#queue: Dynamic[] = [];
	#eof = false;
	#endEmitted = false;
	#worker = new BlockingWorker();
	#needReadable = false;
	#prefetch: boolean;

	/** `prefetch`: read ahead up to 64 KiB while nobody consumes (a child's stdout/stderr, as Node's pipe sockets). */
	constructor(fd: number, options: { autoClose?: boolean; prefetch?: boolean } = {}) {
		super();
		this.fd = fd;
		this.#autoClose = options.autoClose ?? true;
		this.#prefetch = options.prefetch ?? false;
		if (this.#prefetch) this.#request();
		this.on("newListener", (event: unknown) => {
			if (event === "data" && this.readableFlowing !== false) this.resume();
			else if (event === "readable") {
				this.readableFlowing = false;
				this.#needReadable = true;
				this.#request();
			}
		});
	}

	get readableEncoding(): string | null {
		return this.#decoder === null ? null : this.#decoder.encoding;
	}

	get readableLength(): number {
		let n = 0;
		for (const chunk of this.#queue) n += chunk.length;
		return n;
	}

	setEncoding(encoding: string): this {
		const enc = normalizeEncoding(encoding);
		if (enc === undefined || enc === "buffer") throw unknownEncoding(encoding);
		this.#decoder = new ChunkDecoder(enc);
		const pending = this.#queue;
		this.#queue = [];
		for (const chunk of pending) {
			const text = typeof chunk === "string" ? chunk : this.#decoder.write(chunk);
			if (text !== "") this.#queue.push(text);
		}
		return this;
	}

	pause(): this {
		if (this.readableFlowing !== false) {
			this.readableFlowing = false;
			this.emit("pause");
		}
		return this;
	}

	resume(): this {
		if (!this.readableFlowing) {
			this.readableFlowing = true;
			nextTick(() => {
				this.emit("resume");
				this.#flow();
			});
		}
		return this;
	}

	isPaused(): boolean {
		return this.readableFlowing === false;
	}

	/** Paused mode: everything buffered (`size` bytes or characters when given), else `null`. */
	read(size?: number): Dynamic {
		if (this.#queue.length === 0) {
			this.#needReadable = true;
			if (this.#eof) this.#maybeEnd();
			else this.#request();
			return null;
		}
		let result: Dynamic;
		if (typeof this.#queue[0] === "string") result = this.#queue.join("");
		else result = Buffer.concat(this.#queue);
		this.#queue = [];
		if (size !== undefined && size < result.length) {
			if (!this.#eof && size > 0 && result.length < size) {
				this.#queue = [result];
				return null;
			}
			this.#queue = [result.slice(size)];
			result = result.slice(0, size);
		}
		this.#needReadable = true;
		if (this.#eof) nextTick(() => this.#maybeEnd());
		else this.#request();
		return result;
	}

	pipe(dest: Dynamic, options: { end?: boolean } = {}): Dynamic {
		const onData = (chunk: unknown) => {
			if (dest.write(chunk) === false && typeof dest.once === "function") {
				this.pause();
				dest.once("drain", () => this.resume());
			}
		};
		this.on("data", onData);
		if (options.end !== false) this.once("end", () => dest.end());
		if (typeof dest.emit === "function") dest.emit("pipe", this);
		this.resume();
		return dest;
	}

	unpipe(dest?: Dynamic): this {
		for (const listener of this.listeners("data")) this.off("data", listener as Dynamic);
		if (dest !== undefined && typeof dest.emit === "function") dest.emit("unpipe", this);
		this.pause();
		return this;
	}

	ref(): this {
		this.#worker.hold.ref();
		return this;
	}

	unref(): this {
		this.#worker.hold.unref();
		return this;
	}

	destroy(error?: Error): this {
		if (this.destroyed) return this;
		this.destroyed = true;
		this.readable = false;
		this.#closeFd();
		nextTick(() => {
			if (error) this.emit("error", error);
			this.closed = true;
			this.emit("close");
		});
		return this;
	}

	async *[Symbol.asyncIterator](): AsyncGenerator<Dynamic> {
		const pending: Dynamic[] = [];
		let done = false;
		let failure: Dynamic = null;
		let wake: Dynamic = null;
		const notify = () => {
			const w = wake;
			wake = null;
			w?.();
		};
		const onData = (chunk: Dynamic) => {
			pending.push(chunk);
			this.pause();
			notify();
		};
		const onEnd = () => {
			done = true;
			notify();
		};
		const onError = (err: Dynamic) => {
			failure = err;
			notify();
		};
		this.on("data", onData);
		this.once("end", onEnd);
		this.once("close", onEnd);
		this.once("error", onError);
		try {
			for (;;) {
				if (pending.length > 0) {
					yield pending.shift();
					if (pending.length === 0) this.resume();
					continue;
				}
				if (failure !== null) throw failure;
				if (done) return;
				const { promise, resolve } = Promise.withResolvers<void>();
				wake = resolve;
				this.resume();
				await promise;
			}
		} finally {
			this.off("data", onData);
			this.off("end", onEnd);
			this.off("close", onEnd);
			this.off("error", onError);
			if (!done && failure === null) this.destroy();
		}
	}

	/** Delivers buffered chunks in flowing mode, then asks for more. */
	#flow(): void {
		while (this.readableFlowing && this.#queue.length > 0 && !this.destroyed) this.emit("data", this.#queue.shift());
		if (!this.readableFlowing || this.destroyed) return;
		if (this.#eof) this.#maybeEnd();
		else this.#request();
	}

	#maybeEnd(): void {
		if (this.#endEmitted || this.#queue.length > 0 || this.destroyed) return;
		this.#endEmitted = true;
		this.readableEnded = true;
		this.readable = false;
		nextTick(() => {
			this.emit("end");
			this.#closeFd();
			if (!this.closed) {
				this.closed = true;
				this.emit("close");
			}
		});
	}

	/** Asks the helper thread for the next chunk (at most one read in flight). */
	#request(): void {
		if (this.#worker.busy || this.#worker.stopped || this.#eof || this.destroyed) return;
		const fd = this.fd;
		this.#worker.run(() => posix.read(fd, CHUNK)).then((outcome) => this.#receive(outcome[0], outcome[1]));
	}

	#receive(data: Dynamic, error: Dynamic): void {
		if (this.#worker.stopped) {
			this.#closeNow();
			return;
		}
		if (error !== null) {
			this.#eof = true;
			this.destroy(errnoException(error, "read") as Error);
			return;
		}
		if (builtins.len(data) === 0) {
			this.#eof = true;
			if (this.#decoder !== null) {
				const tail = this.#decoder.end();
				if (tail !== "") this.#queue.push(tail);
			}
		} else {
			const bytes = Buffer.from(data);
			if (this.#decoder === null) this.#queue.push(bytes);
			else {
				const text = this.#decoder.write(bytes);
				if (text !== "") this.#queue.push(text);
			}
		}
		if (this.readableFlowing) this.#flow();
		else if (this.#needReadable) {
			this.#needReadable = false;
			this.emit("readable");
			if (this.#eof && this.#queue.length === 0) this.#maybeEnd();
		} else if (this.#prefetch && this.readableLength < HIGH_WATER_MARK) this.#request();
	}

	/** Stops reading and closes the descriptor (after the read in flight, if any). */
	#closeFd(): void {
		this.#worker.stop();
		if (!this.#worker.busy) this.#closeNow();
	}

	#closeNow(): void {
		const fd = this.fd;
		this.fd = -1;
		if (this.#autoClose && fd >= 0) closeQuietly(fd);
	}
}

/** Closes `fd`, ignoring an already-closed descriptor. */
export function closeQuietly(fd: number): void {
	try {
		posix.close(fd);
	} catch (e) {
		if (!(e instanceof OSError)) throw e;
	}
}

const WRITE_HIGH_WATER_MARK = 16384;

interface PendingWrite {
	bytes: Uint8Array;
	callback: Callback | undefined;
}

/** A writable side of a pipe: writes queue and run on the helper thread, in order. */
export class FdWritable extends EventEmitter {
	fd: number;
	writable = true;
	writableEnded = false;
	writableFinished = false;
	writableNeedDrain = false;
	destroyed = false;
	closed = false;
	bytesWritten = 0;
	#autoClose: boolean;
	#defaultEncoding = "utf8";
	#worker = new BlockingWorker();
	#pending: PendingWrite[] = [];
	#queued = 0;
	#endCallbacks: Callback[] = [];

	constructor(fd: number, options: { autoClose?: boolean } = {}) {
		super();
		this.fd = fd;
		this.#autoClose = options.autoClose ?? true;
	}

	get writableLength(): number {
		return this.#queued;
	}

	get writableHighWaterMark(): number {
		return WRITE_HIGH_WATER_MARK;
	}

	setDefaultEncoding(encoding: string): this {
		const enc = normalizeEncoding(encoding);
		if (enc === undefined) throw unknownEncoding(encoding);
		this.#defaultEncoding = enc;
		return this;
	}

	write(chunk: unknown, encoding?: string | Callback, cb?: Callback): boolean {
		if (typeof encoding === "function") {
			cb = encoding;
			encoding = undefined;
		}
		if (chunk === null) throw codedError("ERR_STREAM_NULL_VALUES", "May not write null values to stream", TypeError);
		const bytes = chunkBytes(chunk, encoding ?? this.#defaultEncoding);
		if (this.writableEnded || this.destroyed) {
			const err = this.destroyed
				? codedError("ERR_STREAM_DESTROYED", "Cannot call write after a stream was destroyed")
				: codedError("ERR_STREAM_WRITE_AFTER_END", "write after end");
			nextTick(() => {
				cb?.(err);
				if (!this.destroyed) this.emit("error", err);
			});
			return false;
		}
		this.#pending.push({ bytes, callback: cb });
		this.#queued += bytes.length;
		this.#pump();
		const ok = this.#queued < WRITE_HIGH_WATER_MARK;
		if (!ok) this.writableNeedDrain = true;
		return ok;
	}

	end(chunk?: unknown, encoding?: string | Callback, cb?: Callback): this {
		if (typeof chunk === "function") {
			cb = chunk as Callback;
			chunk = undefined;
		} else if (typeof encoding === "function") {
			cb = encoding;
			encoding = undefined;
		}
		if (chunk !== undefined && chunk !== null) this.write(chunk, encoding as string | undefined);
		if (cb !== undefined) {
			if (this.writableFinished) nextTick(cb, null);
			else this.#endCallbacks.push(cb);
		}
		if (this.writableEnded) return this;
		this.writableEnded = true;
		this.writable = false;
		if (!this.#worker.busy && this.#pending.length === 0) nextTick(() => this.#finish());
		return this;
	}

	ref(): this {
		this.#worker.hold.ref();
		return this;
	}

	unref(): this {
		this.#worker.hold.unref();
		return this;
	}

	destroy(error?: Error): this {
		if (this.destroyed) return this;
		this.destroyed = true;
		this.writable = false;
		const failed = this.#pending;
		this.#pending = [];
		this.#queued = 0;
		this.#worker.stop();
		if (!this.#worker.busy) this.#closeNow();
		const err = error ?? codedError("ERR_STREAM_DESTROYED", "Cannot call write after a stream was destroyed");
		nextTick(() => {
			for (const write of failed) write.callback?.(err);
			if (error) this.emit("error", error);
			this.#emitClose();
		});
		return this;
	}

	/** Hands the queued writes to the helper thread (one batch in flight). */
	#pump(): void {
		if (this.#worker.busy || this.#worker.stopped || this.#pending.length === 0) return;
		const batch = this.#pending;
		this.#pending = [];
		const fd = this.fd;
		const flush = () => {
			let done = 0;
			for (const write of batch) {
				writeAll(fd, write.bytes);
				done++;
			}
			return done;
		};
		this.#worker.run(flush).then((outcome) => this.#written(batch, outcome[1]));
	}

	#written(batch: PendingWrite[], error: Dynamic): void {
		if (this.#worker.stopped) {
			this.#closeNow();
			return;
		}
		if (error !== null) {
			const err = errnoException(error, "write") as Error;
			for (const write of batch) write.callback?.(err);
			this.destroy(err);
			return;
		}
		for (const write of batch) {
			this.bytesWritten += write.bytes.length;
			this.#queued -= write.bytes.length;
			write.callback?.(null);
		}
		if (this.#pending.length > 0) {
			this.#pump();
			return;
		}
		if (this.writableNeedDrain) {
			this.writableNeedDrain = false;
			this.emit("drain");
		}
		if (this.writableEnded) this.#finish();
	}

	#finish(): void {
		if (this.writableFinished || this.destroyed) return;
		this.writableFinished = true;
		this.#worker.stop();
		this.#closeNow();
		for (const cb of this.#endCallbacks.splice(0)) cb(null);
		this.emit("finish");
		this.#emitClose();
	}

	#emitClose(): void {
		if (this.closed) return;
		this.closed = true;
		this.emit("close");
	}

	#closeNow(): void {
		const fd = this.fd;
		this.fd = -1;
		if (this.#autoClose && fd >= 0) closeQuietly(fd);
	}
}

export default { LoopHold, BlockingWorker, FdReadable, FdWritable, ChunkDecoder, normalizeEncoding, chunkBytes, writeAll, closeQuietly, errnoException };
