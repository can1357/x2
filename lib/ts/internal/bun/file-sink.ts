// internal:bun/file-sink — Bun's `FileSink`: the incremental writer of `Subprocess.stdin`
// (and of `Bun.file(…).writer()`), over a descriptor or a libuv pipe handle
// (src/runtime/webcore/FileSink.rs and the `JSSink` wrapper of src/runtime/webcore/Sink.rs at
// bun-v1.4.4).
//
// `write()` copies its chunk into the sink's buffer and returns the byte count; the buffer
// goes out at the end of the current turn (Bun's auto-flusher), or at once when it reaches
// the high-water mark (64 KiB; `start({ highWaterMark })`). A write the target cannot take now
// (`EAGAIN` on a full pipe) leaves the sink pending: a descriptor is watched through the host
// reactor (ADR 0185), a `Bun.spawn` stdin pipe queues the rest in a `uv_write` (ADR 0202), and
// `write`/`flush`/`end` return a promise of the byte count that settles once the buffer
// drained. `end()` flushes and closes the target; `close()` ends the sink and detaches it,
// after which every method throws. A pending sink keeps the event loop alive unless
// `unref()`ed.

import * as io from "internal:spawn";
import * as errno from "py:errno";
import { Buffer } from "node:buffer";
import { codedError } from "internal:errors";
import { systemError } from "internal:bun/errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const WRITABLE = 2;
const HIGH_WATER_MARK = 64 * 1024;
const EAGAIN: number = errno.EAGAIN;
const CLOSED = 'This FileSink has already been closed. A "direct" ReadableStream terminates its underlying socket once `async pull()` returns.';
const EXPECTS = "write() expects a string, ArrayBufferView, or ArrayBuffer";

/** Constructor guard: only this module makes sinks. */
const kCreate = Symbol("FileSink.create");
/** Owner hook: the child at the other end exited (`Subprocess` stdin). */
export const kProcessExited = Symbol("FileSink.processExited");

let nextSinkId = 1;

interface Pending {
	promise: Promise<number>;
	resolve: (count: number) => void;
	reject: (error: unknown) => void;
	count: number;
}

/** Bytes of a `write()` chunk, copied (the caller may reuse its buffer). */
function chunkBytes(chunk: unknown): Uint8Array {
	if (typeof chunk === "string") return Buffer.from(chunk, "utf8");
	if (ArrayBuffer.isView(chunk)) return new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength).slice();
	if (chunk instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && chunk instanceof SharedArrayBuffer)) {
		return new Uint8Array(chunk as ArrayBuffer).slice();
	}
	throw codedError("ERR_INVALID_ARG_TYPE", EXPECTS, TypeError);
}

export class FileSink {
	#fd: number;
	/** Non-zero when the sink writes to a libuv pipe (`Bun.spawn`'s stdin) instead of a descriptor. */
	#handle: number;
	#sinkId: number;
	/** Buffered chunks; the first is written from `#offset`. */
	#chunks: Uint8Array[] = [];
	#offset = 0;
	#buffered = 0;
	#highWaterMark = HIGH_WATER_MARK;
	#pending: Pending | null = null;
	/** The reactor token while waiting for the descriptor to take more (descriptor mode only). */
	#watch = 0;
	/** A queued pipe write is in flight waiting for the pipe (handle mode only). */
	#writing = false;
	#refed = true;
	#autoFlush = false;
	/** `end()` was called: the descriptor is closed once the buffer drained. */
	#ended = false;
	/** The descriptor is closed (after `end()`, an error or the child's exit). */
	#closed = false;
	/** The child at the other end exited. */
	#exited = false;
	/** `close()` was called: every method throws. */
	#detached = false;
	/** Called once the descriptor is closed. */
	#onClose: (() => void) | null;

	constructor(token: symbol, fd: number, handle: number, onClose: (() => void) | null = null) {
		if (token !== kCreate) throw new TypeError("Illegal constructor");
		this.#fd = fd;
		this.#handle = handle;
		this.#onClose = onClose;
		this.#sinkId = nextSinkId++;
		if (handle === 0) io.setNonblocking(fd, true);
	}

	/** A sink writing to `fd`, which it owns and closes; `onClose` runs once it closed it. */
	static create(fd: number, onClose: (() => void) | null = null): FileSink {
		return new FileSink(kCreate, fd, 0, onClose);
	}

	/** A sink writing to the libuv pipe `handle` (`Bun.spawn`'s stdin), which it owns and closes. */
	static createHandle(handle: number, onClose: (() => void) | null = null): FileSink {
		return new FileSink(kCreate, 0, handle, onClose);
	}

	get sinkId(): number {
		return this.#sinkId;
	}

	write(chunk?: unknown): number | boolean | Promise<number> {
		if (this.#detached) throw new Error(CLOSED);
		if (arguments.length === 0) throw codedError("ERR_MISSING_ARGS", EXPECTS, TypeError);
		const bytes = chunkBytes(chunk);
		if (this.#ended || this.#closed) return true;
		const count = bytes.length;
		if (count === 0) return 0;
		this.#chunks.push(bytes);
		this.#buffered += count;
		if (this.#pending !== null) {
			this.#pending.count += count;
			return this.#pending.promise;
		}
		if (this.#buffered < this.#highWaterMark) {
			this.#scheduleFlush();
			return count;
		}
		const error = this.#drain();
		if (error !== null) throw error;
		if (this.#buffered === 0) return count;
		return this.#startPending(count);
	}

	flush(): number | boolean | undefined | Promise<number> {
		if (this.#detached) throw new Error(CLOSED);
		if (this.#pending !== null) return this.#pending.promise;
		if (this.#exited) return undefined;
		if (this.#ended || this.#closed) return true;
		const before = this.#buffered;
		const error = this.#drain();
		if (error !== null) throw error;
		if (this.#buffered === 0) return before;
		return this.#startPending(before);
	}

	end(error?: unknown): number | Promise<number> {
		if (this.#detached) throw new Error(CLOSED);
		if (this.#pending !== null) {
			this.#ended = true;
			return this.#pending.promise;
		}
		if (this.#ended || this.#closed) return 0;
		this.#ended = true;
		const before = this.#buffered;
		const failure = this.#drain();
		if (failure !== null) {
			this.#close();
			throw failure;
		}
		if (this.#buffered > 0) return this.#startPending(before);
		this.#close();
		void error;
		return before;
	}

	close(): void {
		if (this.#detached) return;
		if (this.#pending === null && !this.#ended && !this.#closed) {
			this.#ended = true;
			this.#drain();
			if (this.#buffered === 0) this.#close();
			else this.#startPending(this.#buffered);
		} else {
			this.#ended = true;
		}
		this.#detached = true;
	}

	start(options?: unknown): void {
		if (this.#detached) throw new Error(CLOSED);
		if (options !== null && typeof options === "object") {
			const hwm = (options as Dynamic).highWaterMark;
			if (typeof hwm === "number" && hwm > 0) this.#highWaterMark = hwm;
		}
	}

	ref(): void {
		this.#refed = true;
		if (this.#handle !== 0) io.pipeRef(this.#handle, true);
		else if (this.#watch !== 0) io.setRef(this.#watch, true);
	}

	unref(): void {
		this.#refed = false;
		if (this.#handle !== 0) io.pipeRef(this.#handle, false);
		else if (this.#watch !== 0) io.setRef(this.#watch, false);
	}

	_getFd(): number {
		return this.#handle === 0 ? this.#fd : io.pipeFd(this.#handle);
	}

	/** The child exited: settle a pending write, stop writing and close. */
	[kProcessExited](): void {
		this.#exited = true;
		this.#chunks = [];
		this.#offset = 0;
		const pending = this.#pending;
		this.#pending = null;
		this.#close();
		pending?.resolve(pending.count);
	}

	get [Symbol.toStringTag](): string {
		return "FileSink";
	}

	/** Writes buffered bytes until done or the descriptor is full; an error closes the sink. */
	#drain(): Error | null {
		if (this.#handle !== 0) return this.#pump();
		while (this.#chunks.length > 0 && !this.#closed) {
			const chunk = this.#chunks[0];
			const written: number = io.write(this.#fd, chunk, this.#offset);
			if (written < 0) {
				if (-written === EAGAIN) return null;
				const error = systemError(-written, "write");
				this.#fail(error);
				return error;
			}
			this.#offset += written;
			this.#buffered -= written;
			if (this.#offset >= chunk.length) {
				this.#chunks.shift();
				this.#offset = 0;
			}
		}
		return null;
	}

	/** Writes buffered bytes to the pipe until it is full; the rest waits for `#onWrote`. */
	#pump(): Error | null {
		while (this.#chunks.length > 0 && !this.#closed && !this.#writing) {
			const chunk = this.#chunks[0];
			const written: number = io.pipeWrite(this.#handle, chunk, this.#offset);
			if (written < 0) {
				if (-written === EAGAIN) {
					this.#writing = true;
					io.pipeWriteAsync(this.#handle, chunk.subarray(this.#offset), 0, (n: number) => this.#onWrote(n));
					return null;
				}
				const error = systemError(-written, "write");
				this.#fail(error);
				return error;
			}
			this.#offset += written;
			this.#buffered -= written;
			if (written === 0) break;
			if (this.#offset >= chunk.length) {
				this.#chunks.shift();
				this.#offset = 0;
			}
		}
		return null;
	}

	/** A queued pipe write finished: continue, or settle the pending flush. */
	#onWrote(written: number): void {
		this.#writing = false;
		if (this.#closed || this.#detached) return;
		if (written < 0) {
			this.#fail(systemError(-written, "write"));
			return;
		}
		this.#offset += written;
		this.#buffered -= written;
		const chunk = this.#chunks[0];
		if (chunk !== undefined && this.#offset >= chunk.length) {
			this.#chunks.shift();
			this.#offset = 0;
		}
		const error = this.#pump();
		if (error !== null) return;
		if (this.#buffered > 0 || this.#writing) return;
		const pending = this.#pending;
		this.#pending = null;
		if (this.#ended) this.#close();
		pending?.resolve(pending.count);
	}

	#startPending(count: number): Promise<number> {
		const { promise, resolve, reject } = Promise.withResolvers<number>();
		this.#pending = { promise, resolve, reject, count };
		if (this.#handle !== 0) {
			const error = this.#pump();
			if (error === null && this.#buffered === 0 && !this.#writing) {
				this.#pending = null;
				if (this.#ended) this.#close();
				resolve(count);
			}
			return promise;
		}
		this.#watch = io.watch(this.#fd, WRITABLE, (bits: number) => this.#onWritable(bits));
		if (!this.#refed) io.setRef(this.#watch, false);
		return promise;
	}

	#onWritable(bits: number): void {
		void bits;
		const error = this.#drain();
		if (error !== null) return;
		if (this.#buffered > 0) return;
		this.#stopWatching();
		const pending = this.#pending;
		this.#pending = null;
		if (this.#ended) this.#close();
		pending?.resolve(pending.count);
	}

	#scheduleFlush(): void {
		if (this.#autoFlush) return;
		this.#autoFlush = true;
		queueMicrotask(() => {
			this.#autoFlush = false;
			if (this.#pending !== null || this.#closed || this.#buffered === 0) return;
			const error = this.#drain();
			if (error === null && this.#buffered > 0) this.#startPending(0);
		});
	}

	#fail(error: Error): void {
		this.#chunks = [];
		this.#offset = 0;
		this.#buffered = 0;
		const pending = this.#pending;
		this.#pending = null;
		this.#close();
		pending?.reject(error);
	}

	#stopWatching(): void {
		if (this.#watch !== 0) {
			io.unwatch(this.#watch);
			this.#watch = 0;
		}
	}

	#close(): void {
		if (this.#closed) return;
		this.#closed = true;
		this.#stopWatching();
		if (this.#handle !== 0) io.pipeClose(this.#handle);
		else io.close(this.#fd);
		const onClose = this.#onClose;
		this.#onClose = null;
		onClose?.();
	}
}


export default { FileSink, kProcessExited };
