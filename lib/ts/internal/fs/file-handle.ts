// Node's FileHandle owns its descriptor. Submitting an operation borrows it until completion;
// close stops new borrowers immediately, but cannot let the OS recycle an in-flight fd.
import { EventEmitter } from "node:events";
import { Interface } from "node:readline";
import { submit } from "internal:fs";
import { codedError, uvException } from "internal:errors";
import { validateBoolean, validateObject } from "internal:validators";
import * as io from "internal:fs/fd";
import { pullSource, makeWriter } from "internal:fs/handle-iter";

// biome-ignore lint/suspicious/noExplicitAny: JS overloads and native Node streams
type Dynamic = any;
interface FileMethods {
	readFile: (fd: number, options?: Dynamic) => Promise<Dynamic>;
	writeFile: (fd: number, data: Dynamic, options?: Dynamic, flag?: "w" | "a") => Promise<void>;
	stat: (fd: number, options?: Dynamic) => Promise<Dynamic>;
	readSync: (fd: number, bytes: Dynamic, offset: number, length: number, position: number | null) => number;
	writeSync: (fd: number, bytes: Dynamic, offset: number, length: number, position: number | null) => number;
	closeSync: (fd: number) => void;
	createReadStream: (path: Dynamic, options: Dynamic) => Dynamic;
	createWriteStream: (path: Dynamic, options: Dynamic) => Dynamic;
}
const abandoned = new FinalizationRegistry<number>((fd) => { void submit("close", fd).catch(() => undefined); });

/** Shared write loop for a stream chunk: a successful short write isn't a finished chunk. */
export async function writeFully(fd: number, bytes: Uint8Array, position: number, signal?: AbortSignal): Promise<void> {
	let offset = 0;
	while (offset < bytes.byteLength) {
		signal?.throwIfAborted();
		const count = await io.write(fd, bytes, offset, bytes.byteLength - offset, position < 0 ? -1 : position + offset);
		if (count === 0) throw codedError("EIO", "write made no progress");
		offset += count;
	}
}

export async function writeVectorFully(fd: number, buffers: Uint8Array[], position: number, signal?: AbortSignal): Promise<void> {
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

/** Private brand-checked borrowing interface used by fs streams without exposing the fd lifetime to JS callers. */
export let borrowFile: <T>(file: FileHandle, op: string, fn: (fd: number, ...args: Dynamic[]) => Promise<T>, ...args: Dynamic[]) => Promise<T>;

export class FileHandle extends EventEmitter {
	#fd: number;
	#ops: FileMethods;
	#pending = 0;
	#drain?: () => void;
	#closing?: Promise<void>;
	#locked = false;

	constructor(fd: number, methods: FileMethods) {
		super(); this.#fd = fd; this.#ops = methods;
		abandoned.register(this, fd, this);
	}
	get fd(): number { return this.#fd; }
	static {
		borrowFile = (file, op, fn, ...args) => file.#use(op, fn, ...args);
	}
	// Bun exposes the method but does not assign async-hooks IDs to file handles.
	getAsyncId(): never { throw new Error("BUN TODO FileHandle.getAsyncId"); }
	#check(syscall: string): number {
		if (this.#fd < 0 || this.#closing) {
			const error: Dynamic = codedError("EBADF", "Bad file descriptor");
			error.syscall = syscall;
			throw error;
		}
		return this.#fd;
	}
	async #use<T>(name: string, fn: (fd: number, ...args: Dynamic[]) => Promise<T>, ...args: Dynamic[]): Promise<T> {
		const fd = this.#check(name);
		this.#pending++;
		try { return await fn(fd, ...args); }
		finally { if (--this.#pending === 0) this.#drain?.(); }
	}
	async #closeFd(): Promise<void> {
		if (this.#pending) {
			const {promise, resolve} = Promise.withResolvers<void>();
			this.#drain = resolve;
			await promise;
		}
		this.#drain = undefined;
		const fd = this.#fd;
		this.#fd = -1;
		await submit("close", fd).catch((e: unknown) => uvException(e, "close"));
	}
	close(): Promise<void> {
		if (this.#closing) return this.#closing;
		if (this.#fd < 0) return Promise.resolve();
		abandoned.unregister(this);
		this.#closing = this.#closeFd();
		this.emit("close");
		return this.#closing;
	}
	#closeSync(): void {
		if (this.#closing || this.#fd < 0) return;
		if (this.#pending) { void this.close(); return; }
		abandoned.unregister(this);
		const fd = this.#fd;
		this.#fd = -1;
		try { this.#ops.closeSync(fd); } finally { this.emit("close"); }
	}
	[Symbol.asyncDispose](): Promise<void> { return this.close(); }

	read(buffer?: Dynamic, offset?: Dynamic, length?: number, position?: Dynamic): Promise<Dynamic> {
		return this.#use("read", io.readResult, buffer, offset, length, position);
	}
	async write(buffer: Dynamic, offset?: Dynamic, length?: Dynamic, position?: Dynamic): Promise<Dynamic> {
		if (ArrayBuffer.isView(buffer) && offset !== null && typeof offset === "object") {
			const opts = offset; offset = opts.offset; length = opts.length; position = opts.position;
		}
		const bytesWritten = await this.#use("write", io.write, buffer, offset, length, position);
		return {buffer, bytesWritten};
	}
	readv(buffers: Dynamic[], position?: Dynamic): Promise<Dynamic> { return this.#use("readv", io.readv, buffers, position); }
	writev(buffers: Dynamic[], position?: Dynamic): Promise<Dynamic> { return this.#use("writev", io.writev, buffers, position); }
	readFile(options?: Dynamic): Promise<Dynamic> { return this.#use("readFile", this.#ops.readFile, options); }
	writeFile(data: Dynamic, options?: Dynamic): Promise<void> { return this.#use("writeFile", this.#ops.writeFile, data, options); }
	appendFile(data: Dynamic, options?: Dynamic): Promise<void> { return this.#use("writeFile", this.#ops.writeFile, data, options, "a"); }
	stat(options?: Dynamic): Promise<Dynamic> { return this.#use("fstat", this.#ops.stat, options); }
	sync(): Promise<void> { return this.#use("fsync", io.fsync); }
	datasync(): Promise<void> { return this.#use("fdatasync", io.fdatasync); }
	truncate(length = 0): Promise<void> { return this.#use("ftruncate", io.ftruncate, length); }
	chmod(mode: string | number): Promise<void> { return this.#use("fchmod", io.fchmod, mode); }
	chown(uid: number, gid: number): Promise<void> { return this.#use("fchown", io.fchown, uid, gid); }
	utimes(atime: Dynamic, mtime: Dynamic): Promise<void> { return this.#use("futimes", io.futimes, atime, mtime); }

	createReadStream(options: Dynamic = {}): Dynamic {
		this.#check("createReadStream");
		return this.#ops.createReadStream(undefined, {...options, fd: this});
	}
	createWriteStream(options: Dynamic = {}): Dynamic {
		this.#check("createWriteStream");
		return this.#ops.createWriteStream(undefined, {...options, fd: this});
	}
	readLines(options?: Dynamic): Interface { return new Interface({input: this.createReadStream(options), crlfDelay: Infinity}); }
	#lock(): void {
		const state = this.#fd < 0 ? "closed" : this.#closing ? "closing" : this.#locked ? "locked" : null;
		if (state) throw codedError("ERR_INVALID_STATE", `Invalid state: The FileHandle is ${state}`);
		this.#locked = true;
	}
	readableWebStream(options: Dynamic = {}): ReadableStream<Uint8Array> {
		validateObject(options, "options");
		const autoClose = options.autoClose ?? false;
		validateBoolean(autoClose, "options.autoClose");
		this.#lock();
		let controller: Dynamic, ended = false;
		const stop = () => {
			if (ended) return;
			ended = true;
			const request = controller.byobRequest;
			controller.close(); request?.respond(0);
		};
		this.once("close", stop);
		const finish = async () => {
			ended = true; this.off("close", stop);
			if (autoClose) await this.close();
		};
		return new ReadableStream({type: "bytes", autoAllocateChunkSize: 16384,
			start(c: Dynamic) { controller = c; },
			pull: async (c: Dynamic) => {
				const req = c.byobRequest;
				try {
					const {bytesRead} = await this.read(req.view);
					if (ended) return;
					if (!bytesRead) c.close();
					req.respond(bytesRead);
					if (!bytesRead) await finish();
				} catch (error) { if (!ended) { await finish(); throw error; } }
			}, cancel: finish,
		});
	}
	#iterHooks() {
		return {
			lock: () => this.#lock(), unlock: () => { this.#locked = false; },
			chunk: (n: number, pos: number) => this.#use("read", io.chunk, n, pos),
			readSync: (buf: Uint8Array, pos: number) => this.#ops.readSync(this.#check("read"), buf, 0, buf.byteLength, pos < 0 ? null : pos),
			write: (buf: Uint8Array, pos: number, signal?: AbortSignal) => this.#use("write", writeFully, buf, pos, signal),
			writev: (bufs: Uint8Array[], pos: number, signal?: AbortSignal) => this.#use("writev", writeVectorFully, bufs, pos, signal),
			writeSync: (buf: Uint8Array, offset: number, pos: number) => this.#ops.writeSync(this.#check("write"), buf, offset, buf.byteLength - offset, pos < 0 ? null : pos),
			close: () => this.close(), closeSync: () => this.#closeSync(),
		};
	}
	pull(...args: Dynamic[]): Dynamic { return pullSource(this.#iterHooks(), args, false); }
	pullSync(...args: Dynamic[]): Dynamic { return pullSource(this.#iterHooks(), args, true); }
	writer(options: Dynamic = {}): Dynamic { return makeWriter(this.#iterHooks(), options); }
}
