// BunFile uses Blob's lazy range representation. Paths are opened for each operation;
// numeric descriptors are borrowed, never closed, and read/write at their current position.
import * as errno from "py:errno";
import * as sys from "py:sys";
import { closeSync, constants, fstatSync, openSync, promises as fs, statSync, type Stats } from "node:fs";
import { statsOf } from "internal:node/fs";
import * as io from "internal:spawn";
import { FileSink } from "internal:bun/file-sink";
import { embedded, standalone } from "internal:bun/embedded";
import { archiveBytes } from "internal:bun/archive";
import { systemError } from "internal:bun/errors";
import { dirname } from "node:path";
import { Blob, blobBytes, blobInternal, blobTypeOf, createBlobFromStore, UNKNOWN_FILE_SIZE, type BlobStore } from "internal:blob";
import { codedError, invalidArgType, uvException } from "internal:errors";
import { submit } from "internal:fs";
import type * as MimeTypes from "internal:mime-types";
import * as natives from "internal:modules";
import { validateInt32 } from "internal:validators";
import { decodeUtf8, isAnyArrayBuffer, setLength, utf8, viewBytes, type Dynamic } from "internal:webstreams/util";
import type * as Readable from "internal:webstreams/readable";
import type { DefaultControllerInternal, ReadableStreamInternal } from "internal:webstreams/readable";

type Target = string | number;

// The stream and MIME modules load on first use: `Bun.stdout` and the other start-up files need neither.
let readableModule: typeof Readable | undefined;
let mimeModule: typeof MimeTypes | undefined;

const abandonedDescriptors = new FinalizationRegistry<number>((fd) => closeSync(fd));

function targetOf(input: Dynamic, destination: boolean): Target {
	if (typeof input === "number") {
		validateInt32(input, "fd", 0);
		return input;
	}
	let path: string;
	if (typeof input === "string") path = input;
	else if (typeof URL === "function" && input instanceof URL) {
		const error = (code: string) => codedError(code, 'URL must be a non-empty "file:" path', TypeError);
		if (input.protocol !== "file:") throw error("ERR_INVALID_URL_SCHEME");
		if (input.hostname && input.hostname !== "localhost") throw error("ERR_INVALID_FILE_URL_HOST");
		if (/%2f/i.test(input.pathname)) throw error("ERR_INVALID_FILE_URL_PATH");
		path = decodeURIComponent(input.pathname);
	} else if ((input instanceof Uint8Array || input instanceof DataView || isAnyArrayBuffer(input)) && input.byteLength > 0) {
		path = decodeUtf8(viewBytes(input), false);
	} else {
		if (destination) throw invalidArgType("destination", ["path", "file descriptor", "Blob"], input);
		throw codedError("ERR_INVALID_ARG_TYPE", "Expected file path string or file descriptor", TypeError);
	}
	if (path.includes("\0")) throw codedError("ERR_INVALID_ARG_VALUE", `The argument 'path' must be a string, Uint8Array, or URL without null bytes. Received ${JSON.stringify(path)}`, TypeError);
	return path;
}

class DiskStore implements BlobStore {
	readonly kind = "file";
	readonly target: Target;
	readonly reference: { path: string } | { fd: number };
	private cachedStat: Stats | undefined;

	constructor(target: Target) {
		this.target = target;
		this.reference = typeof target === "number" ? { fd: target } : { path: target };
	}

	private metadata(): Stats | undefined {
		if (this.cachedStat === undefined) {
			try {
				this.cachedStat = typeof this.target === "number" ? fstatSync(this.target) : statSync(this.target);
			} catch { return undefined; }
		}
		return this.cachedStat;
	}

	get size(): number {
		const st = this.metadata();
		if (st === undefined) return 0;
		return st.isFile() || st.isDirectory() ? st.size : Infinity;
	}

	get lastModified(): number {
		const st = this.metadata();
		return st === undefined ? UNKNOWN_FILE_SIZE : Math.trunc(st.mtimeMs);
	}

	exists(): Promise<boolean> {
		const st = this.metadata();
		return Promise.resolve(st !== undefined && (st.isFile() || st.isFIFO()));
	}

	async stat(): Promise<Stats> {
		const target = this.target;
		if (typeof target === "string") return fs.stat(target);
		return statsOf(await submit("stat", target, true).catch((e: unknown) => uvException(e, "fstat")), false);
	}

	readSync(): null { return null; }

	private open(): number | Promise<number> {
		const target = this.target;
		return typeof target === "number" ? target : submit("open", target, constants.O_RDONLY, 0).catch((e: unknown) => uvException(e, "open", target));
	}

	private async readFrom(fd: number, offset: number, length: number, once: boolean): Promise<Uint8Array> {
		try {
			return new Uint8Array(await submit(once ? "readSome" : "readRange", fd, offset, Math.min(length, UNKNOWN_FILE_SIZE)));
		} catch (e) {
			const path = typeof this.target === "string" ? this.target : undefined;
			if ((e as Dynamic).errno === errno.EISDIR) {
				const error: Dynamic = new Error("Directories cannot be read like files");
				error.code = "EISDIR";
				error.errno = -errno.EISDIR;
				error.syscall = "read";
				if (path !== undefined) error.path = path;
				throw error;
			}
			if ((e as Dynamic).errno === errno.EBADF && path === undefined) fstatSync(fd);
			return uvException(e, "read", path);
		}
	}

	async read(offset: number, length: number): Promise<Uint8Array> {
		const fd = await this.open();
		try { return await this.readFrom(fd, offset, length, false); }
		finally { if (typeof this.target === "string") await submit("close", fd); }
	}

	stream(offset: number, length: number): ReadableStreamInternal {
		const owned = typeof this.target === "string";
		let fd: number | undefined;
		let active = false;
		let finished = false;
		let chunkSize = 256 * 1024;
		const close = async (): Promise<void> => {
			if (owned && fd !== undefined) {
				abandonedDescriptors.unregister(stream);
				const closing = fd;
				fd = undefined;
				await submit("close", closing);
			}
		};
		const { createReadableStream, defaultControllerClose, defaultControllerEnqueue } = readableModule ??= natives.builtin("internal:webstreams/readable");
		const stream = createReadableStream(
			() => undefined,
			async () => {
				active = true;
				try {
					if (fd === undefined) {
						fd = await this.open();
						if (owned) abandonedDescriptors.register(stream, fd, stream);
					}
					if (finished) return;
					const bytes = await this.readFrom(fd, offset, Math.min(chunkSize, length), true);
					if (finished) return;
					offset = 0;
					length -= bytes.length;
					chunkSize = 512 * 1024;
					const controller = stream.controller as DefaultControllerInternal;
					if (bytes.length !== 0) defaultControllerEnqueue(controller, bytes);
					if (bytes.length === 0 || length === 0) {
						finished = true;
						defaultControllerClose(controller);
					}
				} catch (e) {
					finished = true;
					throw e;
				} finally {
					active = false;
					if (finished) await close();
				}
			},
			async () => {
				finished = true;
				// A pending read owns its fd until it returns.
				if (!active) await close();
			},
			0,
		);
		return stream;
	}

	write(blob: Blob, data: unknown, options: unknown): Promise<number> {
		return writeTo(this.target, data, options, "blob.write", blobInternal(blob)!.parts[0]);
	}

	writer(): FileSink {
		// The common sink owns its descriptor; duplicate borrowed fds (including stdio).
		const target = this.target;
		const fd = typeof target === "number" ? io.dup(target) : openSync(target, constants.O_WRONLY | constants.O_CREAT);
		if (fd < 0) throw systemError(-fd, "dup");
		const token = {};
		try {
			const sink = FileSink.create(fd, () => { abandonedDescriptors.unregister(token); });
			sink.start({ highWaterMark: 16384 });
			abandonedDescriptors.register(sink, fd, token);
			return sink;
		} catch (e) {
			closeSync(fd);
			throw e;
		}
	}

	async unlink(): Promise<undefined> {
		if (typeof this.target === "number") throw codedError("ERR_INVALID_ARG_TYPE", "Is not possible to unlink a file descriptor", TypeError);
		await fs.unlink(this.target);
		return undefined;
	}
}

export function file(pathOrFd: unknown, options: Dynamic = undefined): Blob {
	const target = targetOf(pathOrFd, false);
	const explicit = blobTypeOf(options?.type);
	const type = explicit.type || (typeof target === "string" ? (mimeModule ??= natives.builtin("internal:mime-types")).mimeTypeOfFileName(target) : undefined);
	const store = typeof target === "string" ? embedded?.get(target) : undefined;
	if (store) {
		const result = createBlobFromStore(store, 0, store.size, type || "");
		blobInternal(result)!.name = store.path.slice("/$bunfs/root/".length);
		return result;
	}
	const result = createBlobFromStore(new DiskStore(target), 0, UNKNOWN_FILE_SIZE, type || "application/octet-stream");
	const record = blobInternal(result)!;
	if (typeof target === "string") record.name = target;
	if (explicit.type) record.typeKnown = explicit.known;
	return result;
}

export const embeddedFiles = standalone ? standalone.assets.map(([path]) => path).sort().map(path => file(path)) : [];

type DestinationRange = { offset: number; length: number };

function writeTo(target: Target, data: Dynamic, options: Dynamic, method: string, range?: DestinationRange): Promise<number> {
	if (data === null || data === undefined) throw codedError("ERR_INVALID_ARG_TYPE", `${method}(pathOrFdOrBlob, blob) expects a Blob-y thing to write`, TypeError);
	if (typeof data === "string") return writeBytes(target, utf8(data), options);
	if (ArrayBuffer.isView(data) || isAnyArrayBuffer(data)) return writeBytes(target, viewBytes(data), options);
	const archive = archiveBytes(data);
	if (archive !== undefined) return archive.then(bytes => writeBytes(target, bytes, options));
	const blob = blobInternal(data);
	if (blob !== undefined) {
		const store = blob.parts.length === 1 ? blob.parts[0].store : undefined;
		if (store instanceof DiskStore) return copyDisk(store, target, range, options);
		return blobBytes(blob).then((bytes) => writeBytes(target, bytes, options));
	}
	if ((typeof Response === "function" && data instanceof Response) || (typeof Request === "function" && data instanceof Request)) {
		return data.arrayBuffer().then((buffer: ArrayBuffer) => writeBytes(target, new Uint8Array(buffer), options));
	}
	if (typeof ReadableStream === "function" && data instanceof ReadableStream) return new Response(data).arrayBuffer().then((buffer) => writeBytes(target, new Uint8Array(buffer), options));
	if (Array.isArray(data)) return new Blob(data).bytes().then((bytes) => writeBytes(target, bytes, options));
	return writeBytes(target, utf8(`${data}`), options);
}

async function openForWrite(target: Target, options: Dynamic): Promise<number> {
	if (typeof target === "number") {
		if (target === 1) sys.stdout.flush();
		else if (target === 2) sys.stderr.flush();
		return target;
	}
	const flags = constants.O_WRONLY | constants.O_CREAT | constants.O_TRUNC;
	try {
		return await submit("open", target, flags, 0o666);
	} catch (e) {
		const parent = dirname(target);
		if ((e as Dynamic).errno !== errno.ENOENT || options?.createPath === false || parent === "." || parent === target) return uvException(e, "open", target);
		await fs.mkdir(parent, { recursive: true });
		return submit("open", target, flags, 0o666).catch((err: unknown) => uvException(err, "open", target));
	}
}

async function writeBytes(target: Target, bytes: Uint8Array, options: Dynamic): Promise<number> {
	const fd = await openForWrite(target, options);
	try {
		await submit("writeAll", fd, bytes).catch((err: unknown) => uvException(err, "write", typeof target === "string" ? target : undefined));
		return bytes.byteLength;
	} finally {
		if (typeof target === "string") await submit("close", fd);
	}
}

// Bun's native file copy uses the destination's range, not the source Blob's slice.
// Paths replace their contents; an already-open fd retains its current position.
async function copyDisk(store: DiskStore, target: Target, range: DestinationRange | undefined, options: Dynamic): Promise<number> {
	const source = store.target;
	const stat = await store.stat();
	if (stat.isDirectory()) {
		const error: Dynamic = new Error("That doesn't work on folders");
		error.syscall = "fstat";
		if (typeof source === "string") error.path = source;
		throw error;
	}
	const length = Math.min(stat.isFile() ? stat.size : UNKNOWN_FILE_SIZE, range?.length ?? UNKNOWN_FILE_SIZE);
	const limit = Math.max(0, length - (range?.offset ?? 0));
	const reader = typeof source === "number" ? source : await submit("open", source, constants.O_RDONLY, 0).catch((e: unknown) => uvException(e, "open", source));
	try {
		const writer = await openForWrite(target, options);
		try {
			const copied = await submit("copyBytes", reader, writer, limit).catch((e: unknown) => uvException(e, "write", typeof target === "string" ? target : undefined));
			return stat.isFile() && typeof target === "string" ? limit : copied;
		} finally {
			if (typeof target === "string") await submit("close", writer);
		}
	} finally {
		if (typeof source === "string") await submit("close", reader);
	}
}

export function write(destination: Dynamic, data: Dynamic = undefined, options: Dynamic = undefined): Promise<number> {
	const blob = blobInternal(destination);
	if (blob !== undefined) {
		const store = blob.parts.length === 1 ? blob.parts[0].store : undefined;
		if (!(store instanceof DiskStore)) throw codedError("ERR_INVALID_ARG_TYPE", "Cannot write to a Blob backed by bytes, which are always read-only", TypeError);
		return writeTo(store.target, data, options, "Bun.write", blob.parts[0]);
	}
	return writeTo(targetOf(destination, true), data, options, "Bun.write");
}


setLength(write, 1);
export const stdin = file(0);
export const stdout = file(1);
export const stderr = file(2);
