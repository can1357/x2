// Node's file streams share their descriptor lifecycle for path opens, numeric fds and
// FileHandles. _construct gates reads/writes until open; _destroy drains the last I/O before
// closing, including an explicit destroy during a read or a partial write.
import { Readable, Writable } from "node:stream";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, uvException } from "internal:errors";
import { submit } from "internal:fs";
import { nextTick } from "internal:loop";
import { validateBoolean, validateFunction, validateInteger, validateInt32, validateObject } from "internal:validators";
import { FileHandle, type FileOwner, borrowFile, reserveStream, releaseStream, writeFully, writeVectorFully } from "internal:fs/file-handle";
import * as io from "internal:fs/fd";

// biome-ignore lint/suspicious/noExplicitAny: public stream options and callback filesystem overrides
type Dynamic = any;
interface Files {
	path(input: Dynamic): string;
	open(path: string, flags: Dynamic, mode: number): Promise<number>;
	/** Open and the first read as one job: the descriptor, and the bytes or the read's `OSError`. */
	openRead(path: string, flags: Dynamic, mode: number, length: number, position: number): Promise<[number, Dynamic]>;
	close(fd: number): Promise<void>;
}
/** A first read made with the open: its bytes, or the `OSError` the read failed with. */
type Prefetched = { bytes: Uint8Array } | { error: unknown };
function options(input: Dynamic): Dynamic {
	if (typeof input === "string") return {encoding: input};
	if (input == null) return {};
	validateObject(input, "options"); return input;
}

class StreamFile {
	readonly #ops: Files;
	readonly #custom: Dynamic;
	readonly #handle?: FileHandle;
	readonly #stream: Dynamic;
	readonly #onClose: () => void;
	readonly #flush: boolean;
	#pending?: Promise<Dynamic>;
	#prefetched?: Prefetched;
	/** Set when a read or write job closed the descriptor as the destroy would have; its close error, or null. */
	#closed?: unknown;

	constructor(stream: Dynamic, files: Files, path: Dynamic, opts: Dynamic, write: boolean) {
		this.#ops = files; this.#stream = stream; this.#custom = opts.fs;
		this.#flush = write && (opts.flush ?? false);
		if (write && opts.flush !== undefined) validateBoolean(opts.flush, "options.flush");
		this.#onClose = () => stream.destroy();
		const handle = opts.fd;
		if (handle == null) {
			stream.fd = null;
			stream.path = files.path(path);
			stream.flags = opts.flags ?? (write ? "w" : "r");
			stream.mode = opts.mode ?? 0o666;
		} else if (handle instanceof FileHandle) {
			if (this.#custom) throw codedError("ERR_METHOD_NOT_IMPLEMENTED", "FileHandle streams do not support custom fs");
			this.#handle = handle;
			stream.fd = reserveStream(handle);
			try { handle.once("close", this.#onClose); }
			catch (error) { releaseStream(handle); throw error; }
		} else {
			validateInt32(handle, "fd", 0); stream.fd = handle;
		}
		if (this.#custom != null) {
			validateObject(this.#custom, "options.fs");
			if (handle == null) validateFunction(this.#custom.open, "options.fs.open");
			if (opts.autoClose !== false) validateFunction(this.#custom.close, "options.fs.close");
			if (write) {
				if (typeof this.#custom.write !== "function" && typeof this.#custom.writev !== "function") throw invalidArgType("options.fs.write", "Function", this.#custom.write);
				if (this.#flush) validateFunction(this.#custom.fsync, "options.fs.fsync");
			} else validateFunction(this.#custom.read, "options.fs.read");
		}
	}
	#customCall(name: string, ...args: Dynamic[]): Promise<Dynamic> {
		const gate = Promise.withResolvers<Dynamic>();
		this.#custom[name](...args, (err: unknown, result: Dynamic) => err ? gate.reject(err) : gate.resolve(result));
		return gate.promise;
	}
	/**
	 * Opens the path. With `first` (a read stream's first `_read`: its length and position), the
	 * open job also makes that read, which `read` then hands out instead of a round trip.
	 */
	async construct(done: Dynamic, first?: { length: number; position: number }): Promise<void> {
		const stream = this.#stream;
		if (stream.fd !== null) { done(); return; }
		try {
			if (this.#custom) {
				stream.fd = await this.#customCall("open", stream.path, stream.flags, stream.mode);
			} else if (first) {
				const [fd, read] = await this.#ops.openRead(stream.path, stream.flags, stream.mode, first.length, first.position);
				stream.fd = fd;
				this.#prefetched = read instanceof Uint8Array ? { bytes: read } : { error: read };
			} else {
				stream.fd = await this.#ops.open(stream.path, stream.flags, stream.mode);
			}
		} catch (e) { done(e); return; }
		done(); stream.emit("open", stream.fd); stream.emit("ready");
	}
	/** Whether a job may close the descriptor itself when it is done with it: what `destroy` closes next. */
	#mayCloseEarly(autoDestroy: boolean): boolean {
		return autoDestroy && !this.#custom && !this.#handle && !this.#flush && !this.#stream.destroyed;
	}
	async #use<T>(op: string, fn: (fd: number | FileOwner, ...args: Dynamic[]) => Promise<T>, ...args: Dynamic[]): Promise<T> {
		const pending = this.#handle ? borrowFile(this.#handle, op, fn, ...args) : fn(this.#stream.fd, ...args);
		this.#pending = pending;
		try { return await pending; } finally { this.#pending = undefined; }
	}
	async read(n: number, pos: number): Promise<Uint8Array> {
		const prefetched = this.#prefetched;
		if (prefetched) {
			this.#prefetched = undefined;
			if ("error" in prefetched) return uvException(prefetched.error, "read");
			const { bytes } = prefetched;
			if (bytes.byteLength <= n) return bytes;
			this.#prefetched = { bytes: bytes.subarray(n) };
			return bytes.subarray(0, n);
		}
		if (this.#mayCloseEarly(this.#stream._readableState.autoDestroy)) {
			// The read that finds the end also closes the descriptor, as the destroy after
			// `end` would: one round trip instead of two.
			return this.#use("read", async (fd) => {
				const [bytes, closed] = await submit("readClose", fd, n, pos).catch((error: unknown) => uvException(error, "read"));
				if (closed !== undefined) this.#closed = closed;
				return bytes;
			});
		}
		if (!this.#custom) return this.#use("read", io.chunk, n, pos);
		const buf = Buffer.allocUnsafe(n);
		const count = await this.#use("read", (fd) => this.#customCall("read", fd, buf, 0, n, pos < 0 ? null : pos));
		return count === n ? buf : buf.subarray(0, count);
	}
	async write(buffers: Uint8Array[], pos: number, last: boolean): Promise<void> {
		if (last && this.#mayCloseEarly(this.#stream._writableState.autoDestroy)) {
			// The stream's last write also closes the descriptor, as the destroy after
			// `finish` would.
			const bytes = buffers.length === 1 ? buffers[0] : Buffer.concat(buffers);
			return this.#use("write", async (fd) => {
				this.#closed = await submit("writeClose", fd, bytes, pos).catch((error: unknown) => uvException(error, "write"));
			});
		}
		if (!this.#custom) {
			if (buffers.length === 1) return this.#use("write", writeFully, buffers[0], pos);
			return this.#use("writev", writeVectorFully, buffers, pos);
		}
		return this.#use("write", async (fd) => {
			let i = 0, offset = 0;
			while (i < buffers.length) {
				const first = buffers[i];
				if (offset === first.byteLength) { i++; offset = 0; continue; }
				const at = pos < 0 ? null : pos;
				let count: number;
				if (this.#custom.writev && (buffers.length - i > 1 || !this.#custom.write)) {
					const rest = i || offset ? buffers.slice(i) : buffers;
					if (offset) rest[0] = first.subarray(offset);
					count = await this.#customCall("writev", fd, rest, at);
				} else count = await this.#customCall("write", fd, first, offset, first.byteLength - offset, at);
				if (!count) throw codedError("EIO", "write made no progress");
				if (pos >= 0) pos += count;
				offset += count;
				while (i < buffers.length && offset >= buffers[i].byteLength) offset -= buffers[i++].byteLength;
			}
		});
	}
	async destroy(error: unknown, done: Dynamic): Promise<void> {
		const handle = this.#handle, fd = this.#stream.fd;
		if (handle) handle.off("close", this.#onClose);
		if (this.#pending) await this.#pending.catch(() => undefined);
		this.#stream.fd = null;
		if (this.#closed !== undefined) {
			// A job already closed the descriptor; report its close error as the close would.
			const closed = this.#closed;
			this.#closed = undefined;
			if (closed !== null) {
				try { uvException(closed, "close"); } catch (e) { error ??= e; }
			}
		} else if (handle || fd != null) {
			if (this.#flush && (!handle || handle.fd >= 0)) {
				try { await (this.#custom ? this.#customCall("fsync", fd) : handle ? handle.sync() : io.fsync(fd)); } catch (e) { error ??= e; }
			}
			if (handle) releaseStream(handle);
			try { await (this.#custom ? this.#customCall("close", fd) : handle ? handle.close() : this.#ops.close(fd)); } catch (e) { error ??= e; }
		}
		done(error);
	}
}

/** Bind node:fs's existing path normalization/open flags once. FileHandle uses these very
 * same public constructors, not a second pair of streams over an already-open descriptor. */
export function streamClasses(files: Files) {
	class ReadStream extends Readable {
		#file: StreamFile;
		bytesRead = 0;
		constructor(path: Dynamic, input?: Dynamic) {
			const opts = options(input);
			super({highWaterMark: 65536, ...opts, autoDestroy: opts.autoClose ?? true, objectMode: false});
			this.start = opts.start; this.end = opts.end ?? Infinity; this.pos = this.start;
			if (this.start !== undefined) validateInteger(this.start, "start", 0);
			if (this.end !== Infinity) validateInteger(this.end, "end", this.start ?? 0);
			this.#file = new StreamFile(this, files, path, opts, false);
		}
		get pending(): boolean { return this.fd === null; }
		get autoClose(): boolean { return this._readableState.autoDestroy; }
		set autoClose(value: boolean) { this._readableState.autoDestroy = value; }
		_construct(done: Dynamic): void {
			// The first `_read` asks for the high-water mark, bounded by `end`.
			const length = Math.min(this.readableHighWaterMark, this.end - (this.pos ?? 0) + 1);
			void this.#file.construct(done, length > 0 ? { length, position: this.pos ?? -1 } : undefined);
		}
		_destroy(err: unknown, done: Dynamic): void { void this.#file.destroy(err, done); }
		_read(size: number): void {
			const n = Math.min(Math.max(1, size), this.end - (this.pos ?? this.bytesRead) + 1);
			if (n <= 0) { this.push(null); return; }
			this.#file.read(n, this.pos ?? -1).then((bytes) => {
				if (this.destroyed) return;
				if (!bytes.byteLength) { this.push(null); return; }
				this.bytesRead += bytes.byteLength;
				if (this.pos !== undefined) this.pos += bytes.byteLength;
				this.push(Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength));
			}, (err) => this.destroy(err));
		}
		close(cb?: () => void): void { if (cb) { if (this.closed) nextTick(cb); else this.once("close", cb); } this.destroy(); }
	}
	class WriteStream extends Writable {
		#file: StreamFile;
		bytesWritten = 0;
		constructor(path: Dynamic, input?: Dynamic) {
			const opts = options(input);
			super({...opts, autoDestroy: opts.autoClose ?? true, objectMode: false, decodeStrings: true});
			this.start = opts.start; this.pos = this.start;
			if (this.start !== undefined) validateInteger(this.start, "start", 0);
			this.#file = new StreamFile(this, files, path, opts, true);
		}
		get pending(): boolean { return this.fd === null; }
		get autoClose(): boolean { return this._writableState.autoDestroy; }
		set autoClose(value: boolean) { this._writableState.autoDestroy = value; }
		_construct(done: Dynamic): void { void this.#file.construct(done); }
		_destroy(err: unknown, done: Dynamic): void { void this.#file.destroy(err, done); }
		_write(chunk: Dynamic, encoding: string, done: Dynamic): void { this.#write([typeof chunk === "string" ? Buffer.from(chunk, encoding) : chunk], done); }
		_writev(chunks: Dynamic[], done: Dynamic): void { this.#write(chunks.map((entry) => entry.chunk), done); }
		#write(buffers: Uint8Array[], done: Dynamic): void {
			let count = 0; for (const buf of buffers) count += buf.byteLength;
			// After `end()`, the write of everything still buffered is the stream's last.
			const state = this._writableState;
			const last = state.ending && state.length === count;
			this.#file.write(buffers, this.pos ?? -1, last).then(() => {
				this.bytesWritten += count;
				if (this.pos !== undefined) this.pos += count;
				done();
			}, done);
		}
		close(cb?: () => void): void {
			if (cb) { if (this.closed) nextTick(cb); else this.once("close", cb); }
			if (!this.autoClose) this.once("finish", () => this.destroy());
			this.end();
		}
	}
	return {ReadStream, WriteStream};
}
