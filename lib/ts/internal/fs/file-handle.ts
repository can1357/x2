// Node's FileHandle owns its descriptor. Submitting an operation borrows it until completion;
// close stops new borrowers immediately, but cannot let the OS recycle an in-flight fd.
import { EventEmitter } from "node:events";
import type { Interface } from "node:readline";
import type * as Readline from "node:readline";
import * as natives from "internal:modules";
import { closeFileSync, fileFd, submit } from "internal:fs";
import { registerFileHandleTransfer } from "internal:clone";
import { codedError, invalidArgValue, uvException } from "internal:errors";
import { validateBoolean, validateObject } from "internal:validators";
import * as io from "internal:fs/fd";
import type * as HandleIter from "internal:fs/handle-iter";

// The iterator protocol (`pull`, `writer`) and `readLines` load their stream modules on first use.
const handleIter = (): typeof HandleIter => natives.builtin("internal:fs/handle-iter");

// biome-ignore lint/suspicious/noExplicitAny: JS overloads and native Node streams
type Dynamic = any;
interface FileMethods {
	readFile: (fd: FileOwner, options?: Dynamic) => Promise<Dynamic>;
	writeFile: (fd: FileOwner, data: Dynamic, options?: Dynamic, flag?: "w" | "a") => Promise<void>;
	stat: (fd: FileOwner, options?: Dynamic) => Promise<Dynamic>;
	readSync: (fd: number, bytes: Dynamic, offset: number, length: number, position: number | null) => number;
	writeSync: (fd: number, bytes: Dynamic, offset: number, length: number, position: number | null) => number;
	createReadStream: (path: Dynamic, options: Dynamic) => Dynamic;
	createWriteStream: (path: Dynamic, options: Dynamic) => Dynamic;
}
const fileToken = Symbol("FileHandle");
/** Opaque native descriptor owner; a job submitted with this token holds its own lease. */
export interface FileOwner { readonly [fileToken]: true; }
let fileMethods: FileMethods;
export let bindFileMethods: (methods: FileMethods) => (owner: FileOwner) => FileHandle;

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

function writeHandle(fd: FileOwner, buffer: Dynamic, offset?: Dynamic, length?: Dynamic, position?: Dynamic): Promise<number> {
	if (typeof buffer === "string" && (buffer.length & 1) && typeof length === "string" && length.toLowerCase() === "hex") {
		throw invalidArgValue("encoding", length, `is invalid for data of length ${buffer.length}`);
	}
	return io.write(fd, buffer, offset, length, position);
}

/** Private brand-checked borrowing interface used by fs streams without exposing the fd lifetime to JS callers. */
export let borrowFile: <T>(file: FileHandle, op: string, fn: (fd: FileOwner, ...args: Dynamic[]) => Promise<T>, ...args: Dynamic[]) => Promise<T>;

// A stream owns a reservation between system calls, including before its first read.
export let reserveStream: (file: FileHandle) => number;
export let releaseStream: (file: FileHandle) => void;

export class FileHandle extends EventEmitter {
	readonly #owner: FileOwner;
	#streams = 0;
	#pending = 0;
	#drain?: () => void;
	#closing?: Promise<void>;
	#locked = false;

	constructor(token: symbol, owner: FileOwner) {
		super();
		if (token !== fileToken) throw codedError("ERR_ILLEGAL_CONSTRUCTOR", "Illegal constructor", TypeError);
		this.#owner = owner;
	}
	get fd(): number { return fileFd(this.#owner); }
	static {
		const branded = (value: Dynamic): value is FileHandle => value !== null && typeof value === "object" && #owner in value;
		bindFileMethods = (methods) => {
			fileMethods = methods;
			const restore = (owner: FileOwner) => new FileHandle(fileToken, owner);
			registerFileHandleTransfer((file: Dynamic, validate: boolean) => {
				if (!branded(file)) return undefined;
				if (validate && (file.#closing || file.#pending || file.#streams || file.#locked)) return false;
				return file.#owner;
			}, restore);
			return restore;
		};
		borrowFile = async (file, op, fn, ...args) => {
			if (!branded(file)) throw codedError("ERR_INTERNAL_ASSERTION", "handle must be an instance of FileHandle");
			file.#check(op);
			file.#pending++;
			try { return await fn(file.#owner, ...args); }
			finally { if (--file.#pending === 0) file.#drain?.(); }
		};
		reserveStream = (file) => {
			const fd = file.#check("open");
			file.#streams++;
			return fd;
		};
		releaseStream = (file) => { file.#streams--; };
	}
	// Bun exposes the method but does not assign async-hooks IDs to file handles.
	getAsyncId(): never { throw new Error("BUN TODO FileHandle.getAsyncId"); }
	#check(syscall: string): number {
		const fd = fileFd(this.#owner);
		if (fd < 0 || this.#closing) {
			const error: Dynamic = codedError("EBADF", "Bad file descriptor");
			error.syscall = syscall;
			throw error;
		}
		return fd;
	}
	async #closeFd(): Promise<void> {
		if (this.#pending) {
			const {promise, resolve} = Promise.withResolvers<void>();
			this.#drain = resolve;
			await promise;
		}
		this.#drain = undefined;
		await submit("close", this.#owner).catch((e: unknown) => uvException(e, "close"));
	}
	close(): Promise<void> {
		if (this.#closing) return this.#closing;
		if (fileFd(this.#owner) < 0) return Promise.resolve();
		this.#closing = this.#closeFd();
		this.emit("close");
		return this.#closing;
	}
	#closeSync(): void {
		if (this.#closing || fileFd(this.#owner) < 0) return;
		if (this.#pending) { void this.close(); return; }
		try { closeFileSync(this.#owner); }
		catch (error) { uvException(error, "close"); }
		finally { this.emit("close"); }
	}
	[Symbol.asyncDispose](): Promise<void> { return this.close(); }

	read(buffer?: Dynamic, offset?: Dynamic, length?: number, position?: Dynamic): Promise<Dynamic> {
		return borrowFile(this, "read", io.readResult, buffer, offset, length, position);
	}
	async write(buffer: Dynamic, offset?: Dynamic, length?: Dynamic, position?: Dynamic): Promise<Dynamic> {
		if (ArrayBuffer.isView(buffer) && offset !== null && typeof offset === "object") {
			const opts = offset; offset = opts.offset; length = opts.length; position = opts.position;
		}
		const bytesWritten = await borrowFile(this, "write", writeHandle, buffer, offset, length, position);
		return {buffer, bytesWritten};
	}
	readv(buffers: Dynamic[], position?: Dynamic): Promise<Dynamic> { return borrowFile(this, "readv", io.readv, buffers, position); }
	writev(buffers: Dynamic[], position?: Dynamic): Promise<Dynamic> { return borrowFile(this, "writev", io.writev, buffers, position); }
	readFile(options?: Dynamic): Promise<Dynamic> { return borrowFile(this, "readFile", fileMethods.readFile, options); }
	writeFile(data: Dynamic, options?: Dynamic): Promise<void> { return borrowFile(this, "writeFile", fileMethods.writeFile, data, options); }
	appendFile(data: Dynamic, options?: Dynamic): Promise<void> { return borrowFile(this, "writeFile", fileMethods.writeFile, data, options, "a"); }
	stat(options?: Dynamic): Promise<Dynamic> { return borrowFile(this, "fstat", fileMethods.stat, options); }
	sync(): Promise<void> { return borrowFile(this, "fsync", io.fsync); }
	datasync(): Promise<void> { return borrowFile(this, "fdatasync", io.fdatasync); }
	truncate(length = 0): Promise<void> { return borrowFile(this, "ftruncate", io.ftruncate, length); }
	chmod(mode: string | number): Promise<void> { return borrowFile(this, "fchmod", io.fchmod, mode); }
	chown(uid: number, gid: number): Promise<void> { return borrowFile(this, "fchown", io.fchown, uid, gid); }
	utimes(atime: Dynamic, mtime: Dynamic): Promise<void> { return borrowFile(this, "futimes", io.futimes, atime, mtime); }

	createReadStream(options: Dynamic = {}): Dynamic {
		this.#check("createReadStream");
		return fileMethods.createReadStream(undefined, {...options, fd: this});
	}
	createWriteStream(options: Dynamic = {}): Dynamic {
		this.#check("createWriteStream");
		return fileMethods.createWriteStream(undefined, {...options, fd: this});
	}
	readLines(options?: Dynamic): Interface { return new (natives.builtin("node:readline") as typeof Readline.default).Interface({input: this.createReadStream(options), crlfDelay: Infinity}); }
	#lock(): void {
		const state = fileFd(this.#owner) < 0 ? "closed" : this.#closing ? "closing" : this.#locked ? "locked" : null;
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
			chunk: (n: number, pos: number) => borrowFile(this, "read", io.chunk, n, pos),
			readSync: (buf: Uint8Array, pos: number) => fileMethods.readSync(this.#check("read"), buf, 0, buf.byteLength, pos < 0 ? null : pos),
			write: (buf: Uint8Array, pos: number, signal?: AbortSignal) => borrowFile(this, "write", writeFully, buf, pos, signal),
			writev: (bufs: Uint8Array[], pos: number, signal?: AbortSignal) => borrowFile(this, "writev", writeVectorFully, bufs, pos, signal),
			writeSync: (buf: Uint8Array, offset: number, pos: number) => fileMethods.writeSync(this.#check("write"), buf, offset, buf.byteLength - offset, pos < 0 ? null : pos),
			close: () => this.close(), closeSync: () => this.#closeSync(),
		};
	}
	pull(...args: Dynamic[]): Dynamic { return handleIter().pullSource(this.#iterHooks(), args, false); }
	pullSync(...args: Dynamic[]): Dynamic { return handleIter().pullSource(this.#iterHooks(), args, true); }
	writer(options: Dynamic = {}): Dynamic { return handleIter().makeWriter(this.#iterHooks(), options); }
}
