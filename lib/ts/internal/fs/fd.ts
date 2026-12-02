// Bun's numeric-descriptor promise APIs. A worker owns all syscall buffers; read completions
// scatter their initialized bytes back into the caller's views, never a stale VM pointer.
import { Buffer } from "node:buffer";
import { fileFd, submit } from "internal:fs";
import type { FileOwner } from "internal:fs/file-handle";
import { invalidArgType, outOfRange, uvException } from "internal:errors";
import { validateArray, validateInt32, validateInteger, validateObject } from "internal:validators";
import { lengthOf, modeOf, ownerId, timestampOf } from "internal:fs/metadata";

// biome-ignore lint/suspicious/noExplicitAny: JS fs overloads and Python OSError boundary
type Dynamic = any;
type Descriptor = number | FileOwner;

function validateFd(fd: Descriptor): void {
	validateInt32(typeof fd === "number" ? fd : (fileFd(fd) ?? fd), "fd", 0);
}

function run(op: string, syscall: string, fd: Descriptor, ...args: Dynamic[]): Promise<Dynamic> {
	validateFd(fd);
	return submit(op, fd, ...args).catch((error: unknown) => uvException(error, syscall));
}

function at(position: Dynamic, length = 0): number | bigint {
	if (position == null) return -1;
	if (typeof position === "bigint") {
		const max = 9223372036854775807n - BigInt(length);
		if (position < -1n || position > max) throw outOfRange("position", `>= -1 and <= ${max}`, position);
		return position;
	}
	validateInteger(position, "position", -1);
	return position;
}

function view(buffer: Dynamic): Uint8Array {
	if (!ArrayBuffer.isView(buffer)) throw invalidArgType("buffer", ["Buffer", "TypedArray", "DataView"], buffer);
	return buffer instanceof Uint8Array ? buffer : new Uint8Array(buffer.buffer, buffer.byteOffset, buffer.byteLength);
}

function range(size: number, offset: number, length: number): void {
	validateInteger(offset, "offset", 0, size);
	validateInteger(length, "length", 0, size - offset);
}

/** Used by streams which can take ownership of the read rather than supply a view. */
export function chunk(fd: Descriptor, length: number, position: number | bigint): Promise<Uint8Array> {
	return run("fdRead", "read", fd, length, position);
}

function readInto(fd: Descriptor, buffer: Dynamic, offset = 0, length?: number, position?: Dynamic): Promise<number> {
	validateFd(fd);
	const target = view(buffer);
	offset ??= 0;
	length ??= target.byteLength - offset;
	range(target.byteLength, offset, length);
	const pos = at(position, length);
	if (length === 0) return Promise.resolve(0);
	return chunk(fd, length, pos).then((bytes) => { target.set(bytes, offset); return bytes.byteLength; });
}

export async function read(fd: Descriptor, buffer: Dynamic, offset?: number, length?: number, position?: Dynamic): Promise<number> {
	return readInto(fd, buffer, offset, length, position);
}

/** Node's read overloads, used by FileHandle and by the public multiple-result callback. */
export function readResult(fd: Descriptor, buffer?: Dynamic, offset?: Dynamic, length?: number, position?: Dynamic): Promise<Dynamic> {
	if (!ArrayBuffer.isView(buffer)) {
		if (buffer != null) validateObject(buffer, "options");
		const opts = buffer;
		buffer = opts?.buffer ?? Buffer.alloc(16384);
		offset = opts?.offset; length = opts?.length; position = opts?.position;
	} else if (offset !== null && typeof offset === "object") {
		const opts = offset; offset = opts.offset; length = opts.length; position = opts.position;
	}
	return readInto(fd, buffer, offset, length, position).then((bytesRead) => ({buffer, bytesRead}));
}

export async function write(fd: Descriptor, buffer: Dynamic, offset?: Dynamic, length?: Dynamic, position?: Dynamic): Promise<number> {
	validateFd(fd);
	let bytes: Uint8Array;
	if (typeof buffer === "string") {
		bytes = Buffer.from(buffer, typeof length === "string" ? length : "utf8");
		position = typeof offset === "number" ? offset : null;
	} else {
		bytes = view(buffer);
		// `write(fd, buffer, {offset, length, position})`.
		if (offset !== null && typeof offset === "object") ({offset, length, position} = offset);
		offset ??= 0;
		length ??= bytes.byteLength - offset;
		range(bytes.byteLength, offset, length);
		if (offset !== 0 || length !== bytes.byteLength) bytes = bytes.subarray(offset, offset + length);
	}
	const pos = at(position);
	if (bytes.byteLength === 0) return 0;
	return run("fdWrite", "write", fd, bytes, pos);
}

function vectorLength(buffers: Dynamic[]): number {
	validateArray(buffers, "buffers");
	let size = 0;
	for (const buffer of buffers) {
		if (!ArrayBuffer.isView(buffer)) throw invalidArgType("buffers", "ArrayBufferView[]", buffers);
		size += buffer.byteLength;
	}
	validateInteger(size, "length", 0, 0xffffffff);
	return size;
}

export async function readv(fd: Descriptor, buffers: Dynamic[], position?: Dynamic): Promise<{bytesRead: number; buffers: Dynamic[]}> {
	validateFd(fd);
	const length = vectorLength(buffers);
	const pos = at(position);
	if (length === 0) return {bytesRead: 0, buffers};
	// Capture the destinations before yielding: the array itself need not be immutable.
	const targets = buffers.map(view);
	const bytes = await run("fdRead", "readv", fd, length, pos);
	let offset = 0;
	for (const target of targets) {
		if (offset === bytes.byteLength) break;
		const end = Math.min(offset + target.byteLength, bytes.byteLength);
		target.set(bytes.subarray(offset, end));
		offset = end;
	}
	return {bytesRead: bytes.byteLength, buffers};
}

export async function writev(fd: Descriptor, buffers: Dynamic[], position?: Dynamic): Promise<{bytesWritten: number; buffers: Dynamic[]}> {
	validateFd(fd);
	const length = vectorLength(buffers);
	const pos = at(position);
	const bytesWritten = length ? await run("fdWritev", "writev", fd, buffers, pos, length) : 0;
	return {bytesWritten, buffers};
}

export async function fsync(fd: Descriptor): Promise<void> { return run("fsync", "fsync", fd); }
export async function fdatasync(fd: Descriptor): Promise<void> { return run("fdatasync", "fdatasync", fd); }
export async function ftruncate(fd: Descriptor, length = 0): Promise<void> { return run("ftruncate", "ftruncate", fd, lengthOf(length)); }
export async function fchmod(fd: Descriptor, mode: string | number): Promise<void> { return run("fchmod", "fchmod", fd, modeOf(mode)); }
export async function fchown(fd: Descriptor, uid: number, gid: number): Promise<void> { return run("fchown", "fchown", fd, ownerId(uid, "uid"), ownerId(gid, "gid")); }
export async function futimes(fd: Descriptor, atime: Dynamic, mtime: Dynamic): Promise<void> { return run("futimes", "futimes", fd, timestampOf(atime, "atime"), timestampOf(mtime, "mtime")); }
