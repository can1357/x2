// Bun.Archive uses libarchive for PAX/USTAR/GNU tar, concatenated members, and sparse data.
// Writing to disk is descriptor-relative: no pathname from the archive is passed to an
// operation that could follow a symlink outside the extraction root.
import * as errno from "py:errno";
import * as posix from "py:posix";
import type * as Ffi from "bun:ffi";
import { Buffer } from "node:buffer";
import { promises as fs } from "node:fs";
import { blobBytes, blobBytesSync, blobInternal, createBlob, createFile, type Blob } from "internal:blob";
import { invalidArguments, describeReceived, systemError } from "internal:bun/errors";
import { Glob } from "internal:bun/glob";
import { codedError } from "internal:errors";
import { builtin } from "internal:modules";
import { callKw } from "internal:py";
import { copyBytes, isAnyArrayBuffer, redefineInOrder, setLength, utf8 } from "internal:webstreams/util";
import { gzipSync } from "internal:bun/compression";
import { ObjectDefineProperty } from "internal:primordials";

type Bytes = Uint8Array | Promise<Uint8Array>;
type Fields = { compress?: unknown; level?: unknown; glob?: unknown };
type NativeValue = number | bigint;
type NativeFunction = (...args: NativeValue[]) => number;
type ABI = { args?: string[]; returns: string };
const int = (...args: string[]): ABI => ({ args, returns: "int" });
const pointer = (...args: string[]): ABI => ({ args, returns: "ptr" });
const unit = (...args: string[]): ABI => ({ args, returns: "void" });
const signed = (...args: string[]): ABI => ({ args, returns: "i64_fast" });
const P = "ptr";
const size = "u64_fast";
const signatures = {
	archive_read_new: pointer(),
	archive_read_free: int(P),
	archive_read_support_format_tar: int(P),
	archive_read_support_filter_gzip: int(P),
	archive_read_set_options: int(P, P),
	archive_read_open_memory: int(P, P, size),
	archive_read_next_header: int(P, P),
	archive_read_data_block: int(P, P, P, P),
	archive_filter_count: int(P),
	archive_filter_bytes: signed(P, "int"),
	archive_error_string: pointer(P),
	archive_entry_pathname: pointer(P),
	archive_entry_symlink: pointer(P),
	archive_entry_filetype: int(P),
	archive_entry_perm: int(P),
	archive_entry_size: signed(P),
	archive_entry_mtime: signed(P),
	archive_entry_new: pointer(),
	archive_entry_clear: pointer(P),
	archive_entry_free: unit(P),
	archive_entry_set_pathname: unit(P, P),
	archive_entry_set_size: unit(P, "i64_fast"),
	archive_entry_set_filetype: unit(P, "uint32_t"),
	archive_entry_set_perm: unit(P, "uint32_t"),
	archive_entry_set_mtime: unit(P, "i64_fast", "i64_fast"),
	archive_write_new: pointer(),
	archive_write_free: int(P),
	archive_write_set_format_pax_restricted: int(P),
	archive_write_set_bytes_in_last_block: int(P, "int"),
	archive_write_open_memory: int(P, P, size, P),
	archive_write_header: int(P, P),
	archive_write_data: signed(P, P, size),
	archive_write_finish_entry: int(P),
	archive_write_close: int(P),
};
type ArchiveNative = Record<keyof typeof signatures, NativeFunction>;
let cached: { symbols: ArchiveNative } | undefined;
let ffiModule: typeof Ffi | undefined;
const ffi = (): typeof Ffi => ffiModule ??= builtin("bun:ffi");
function lib(): ArchiveNative {
	if (cached !== undefined) return cached.symbols;
	const paths = process.platform === "darwin" ? ["/usr/lib/libarchive.dylib"] : ["libarchive.so.13", "libarchive.so"];
	let error: unknown;
	for (const path of paths) {
		try {
			const opened: { symbols: ArchiveNative } = ffi().dlopen(path, signatures);
			cached = opened;
			return opened.symbols;
		} catch (e) { error = e; }
	}
	throw error;
}

const BLOCK = 512;
const RECORD = 20 * BLOCK;
const DIRECTORY = 0o040000;
const REGULAR = 0o100000;
const SYMLINK = 0o120000;
const KIND = 0o170000;
const MiB = 1024 * 1024;
const concatOption = utf8("read_concatenated_archives\0");
const rounded = (n: number, block: number): number => Math.ceil(n / block) * block;

function compression(options: Fields | null | undefined): number {
	if (options == null) return 0;
	if (typeof options !== "object" && typeof options !== "function") throw invalidArguments("Archive: options must be an object");
	const compress = options.compress;
	if (compress == null || compress === "") return 0;
	if (typeof compress !== "string") throw invalidArguments("Archive: compress option must be a string");
	if (compress !== "gzip") throw invalidArguments('Archive: compress option must be "gzip"');
	const level = options.level;
	if (level == null) return 6;
	if (typeof level !== "number") throw invalidArguments("Archive: level must be a number");
	const intLevel = Math.trunc(level);
	if (!(intLevel >= 1 && intLevel <= 12)) throw invalidArguments("Archive: level must be between 1 and 12");
	return intLevel;
}

function archiveError(a: number, fallback: string): Error {
	const message = lib().archive_error_string(a);
	return new Error(pathString(message) || fallback);
}

type Member = { path: Uint8Array; data: Bytes };
function pack(members: readonly Member[], contents: readonly Uint8Array[], time: number): Uint8Array {
	const f = lib();
	let capacity = 2 * BLOCK;
	const { ptr, read } = ffi();
	for (let i = 0; i < members.length; i++) {
		const { path } = members[i];
		capacity += BLOCK + rounded(contents[i].byteLength, BLOCK);
		// The restricted PAX writer needs at most one extra header and a path/charset record.
		if (path.length > 101 || path.some(byte => byte > 127)) capacity += BLOCK + rounded(path.length + 128, BLOCK);
	}
	const output = new Uint8Array(rounded(capacity, RECORD));
	const used = new Uint8Array(8);
	const writer = f.archive_write_new();
	if (!writer) throw new Error("Failed to create tarball: OutOfMemory");
	let entry = 0;
	try {
		if (f.archive_write_set_format_pax_restricted(writer) !== 0 ||
			f.archive_write_set_bytes_in_last_block(writer, RECORD) !== 0 ||
			f.archive_write_open_memory(writer, ptr(output), output.byteLength, ptr(used)) !== 0) {
			throw archiveError(writer, "Failed to create tarball: ArchiveOpenError");
		}
		entry = f.archive_entry_new();
		if (!entry) throw new Error("Failed to create tarball: OutOfMemory");
		for (let i = 0; i < members.length; i++) {
			const { path } = members[i];
			const data = contents[i];
			f.archive_entry_clear(entry);
			f.archive_entry_set_pathname(entry, ptr(path));
			f.archive_entry_set_size(entry, data.byteLength);
			f.archive_entry_set_filetype(entry, REGULAR);
			f.archive_entry_set_perm(entry, 0o644);
			f.archive_entry_set_mtime(entry, time, 0);
			if (f.archive_write_header(writer, entry) < -20 ||
				(data.byteLength && f.archive_write_data(writer, ptr(data), data.byteLength) !== data.byteLength) ||
				f.archive_write_finish_entry(writer) !== 0) {
				throw archiveError(writer, "Failed to create tarball: ArchiveWriteError");
			}
		}
		if (f.archive_write_close(writer) !== 0) throw archiveError(writer, "Failed to create tarball: ArchiveCloseError");
		return output.subarray(0, Number(read.u64(ptr(used))));
	} finally {
		if (entry) f.archive_entry_free(entry);
		f.archive_write_free(writer);
	}
}

function source(input: unknown, message: string): Bytes {
	const blob = blobInternal(input);
	if (blob !== undefined) return blobBytesSync(blob) ?? blobBytes(blob);
	if (ArrayBuffer.isView(input) || isAnyArrayBuffer(input)) return copyBytes(input);
	if (input === null || (typeof input !== "object" && typeof input !== "function")) throw invalidArguments(message);
	const members: Member[] = [];
	const contents: Uint8Array[] = [];
	const time = Math.floor(Date.now() / 1000);
	let pending = false;
	// Snapshot the own keys before reading values (getters may mutate the source).
	for (const name of Object.keys(input)) {
		if (name === "") continue;
		const desc = Object.getOwnPropertyDescriptor(input, name);
		if (desc === undefined || !desc.enumerable) continue;
		const value: unknown = desc.get === undefined ? desc.value : Reflect.get(input, name);
		const record = blobInternal(value);
		let data: Bytes;
		if (record !== undefined) data = blobBytesSync(record) ?? blobBytes(record);
		else if (ArrayBuffer.isView(value) || isAnyArrayBuffer(value)) data = copyBytes(value);
		else data = utf8(`${value}`);
		members.push({ path: utf8(`${name}\0`), data });
		if (data instanceof Uint8Array) contents.push(data);
		else pending = true;
	}
	return pending ? Promise.all(members.map(member => member.data)).then(bytes => pack(members, bytes, time)) : pack(members, contents, time);
}

class ArchiveReader {
	readonly #source: Uint8Array;
	readonly #scratch = new Uint8Array(24);
	readonly #address: number;
	readonly #gzipLimit: number;
	readonly native: ArchiveNative;
	readonly handle: number;

	constructor(bytes: Uint8Array, extraction: boolean) {
		this.#source = bytes;
		const { ptr } = ffi();
		this.#address = ptr(this.#scratch);
		const f = this.native = lib();
		const a = this.handle = f.archive_read_new();
		if (!a) throw new Error("OutOfMemory");
		f.archive_read_support_format_tar(a);
		f.archive_read_support_filter_gzip(a);
		f.archive_read_set_options(a, ptr(concatOption));
		if (f.archive_read_open_memory(a, bytes.length === 0 ? 0 : ptr(this.#source), bytes.length) !== 0) {
			const error = extraction ? new Error("ReadError") : archiveError(a, "ReadError");
			this.close();
			throw error;
		}
		this.#gzipLimit = f.archive_filter_count(a) > 2 ? Math.max(64 * MiB, bytes.length * 1032) : 0;
	}

	close(): void { this.native.archive_read_free(this.handle); }

	#checkGzip(): void {
		if (this.#gzipLimit && this.native.archive_filter_bytes(this.handle, 0) > this.#gzipLimit) {
			throw new Error("ReadError");
		}
	}

	next(extraction: boolean): number {
		for (;;) {
			const result = this.native.archive_read_next_header(this.handle, this.#address);
			this.#checkGzip();
			if (result === 1) return 0; // ARCHIVE_EOF
			if (result === -10) continue; // ARCHIVE_RETRY
			if (result < -20) throw extraction ? new Error("ReadError") : archiveError(this.handle, "ReadError");
			return ffi().read.ptr(this.#address);
		}
	}

	*blocks(extraction: boolean): Generator<{ offset: number; data: Uint8Array }, void, unknown> {
		const { read, toArrayBuffer } = ffi();
		for (;;) {
			const address = this.#address;
			const result = this.native.archive_read_data_block(this.handle, address, address + 8, address + 16);
			this.#checkGzip();
			if (result === 1) return;
			if (result !== 0) throw extraction ? new Error("ReadError") : archiveError(this.handle, "ReadError");
			const length = Number(read.u64(address, 8));
			if (length !== 0) {
				const offset = Number(read.i64(address, 16));
				if (!Number.isSafeInteger(offset) || offset < 0) throw new Error("ReadError");
				yield { offset, data: new Uint8Array(toArrayBuffer(read.ptr(address), 0, length)) };
			}
		}
	}
}

function patternFilter(value: unknown, api: string): ((path: string) => boolean) | undefined {
	if (value == null || value === "") return undefined;
	const values = typeof value === "string" ? [value] : value;
	if (!Array.isArray(values)) throw invalidArguments(`${api}: glob must be a string or array of strings`);
	const positive: Glob[] = [];
	const negative: Glob[] = [];
	for (const element of values) {
		if (typeof element !== "string") throw invalidArguments(`${api}: glob array must contain only strings`);
		if (element.startsWith("!")) {
			if (element.length > 1) negative.push(new Glob(element.slice(1)));
		} else if (element.length) positive.push(new Glob(element));
	}
	if (!(positive.length || negative.length)) return undefined;
	return path => !negative.some(glob => glob.match(path)) && (!positive.length || positive.some(glob => glob.match(path)));
}

function pathString(address: number): string {
	if (!address) return "";
	const { CString } = ffi();
	return String(new CString(address));
}

function unsafeName(path: string): boolean {
	return path.startsWith("/") || path.startsWith("\\") || /^[A-Za-z]:/.test(path) || path.includes("\0");
}

function normalized(path: string): string[] | undefined {
	if (unsafeName(path) || utf8(path).byteLength >= (process.platform === "darwin" ? 1024 : 4096)) return undefined;
	const result: string[] = [];
	for (const item of path.split("/")) {
		if (item === "..") result.pop();
		else if (item && item !== ".") result.push(item);
	}
	return result.length && !unsafeName(result[0]) ? result : undefined;
}

function hasErrno(error: unknown, n: number): boolean {
	return typeof error === "object" && error !== null && "errno" in error && error.errno === n;
}

const blockedLink = Symbol("blocked archive link");

/** Follow only a relative symlink resolved component-by-component below the open root.
 * `O_NOFOLLOW` on every open also rejects replacement of an inspected entry with a link. */
function beneath<T>(root: number, parts: string[], allowLinks: boolean, pathname: string,
	operation: (dir: number, name: string) => T, wholePath: boolean): T | undefined {
	const stack = [root];
	const pending = parts.slice().reverse();
	let links = 0;
	try {
		while (pending.length) {
			const name = pending.pop()!;
			if (!name || name === ".") continue;
			if (name === "..") {
				if (stack.length === 1) throw systemError(errno.EXDEV, "open", pathname);
				posix.close(stack.pop());
				continue;
			}
			const dir = stack[stack.length - 1];
			const at = { dir_fd: dir };
			if (!wholePath && !pending.length && !allowLinks) return operation(dir, name);
			let info;
			try { info = callKw(posix.lstat, [name], at); }
			catch (e) { if (!hasErrno(e, errno.ENOENT)) throw e; }
			if (info !== undefined && (info.st_mode & KIND) === SYMLINK) {
				if (!allowLinks) throw blockedLink;
				if (++links > 40) throw new Error("ReadError");
				const target: string = callKw(posix.readlink, [name], at);
				if (unsafeName(target)) throw systemError(errno.EXDEV, "open", pathname);
				for (const item of target.split("/").reverse()) pending.push(item);
				continue;
			}
			if (!wholePath && !pending.length) return operation(dir, name);
			if (info === undefined) {
				try { callKw(posix.mkdir, [name, 0o777], at); }
				catch (e) { if (!hasErrno(e, errno.EEXIST)) throw e; }
				if (wholePath && !pending.length) return operation(dir, name);
			}
			stack.push(callKw(posix.open, [name, posix.O_RDONLY | posix.O_DIRECTORY | posix.O_NOFOLLOW, 0], at));
		}
		return undefined;
	} finally {
		while (stack.length > 1) posix.close(stack.pop());
	}
}

function writeEntry(reader: ArchiveReader, dir: number, name: string, mode: number, size: number): boolean {
	if (!Number.isSafeInteger(size)) throw new Error("ReadError");
	const fd = callKw(posix.open, [name, posix.O_WRONLY | posix.O_CREAT | posix.O_NOFOLLOW | posix.O_NONBLOCK, mode], { dir_fd: dir });
	try {
		if ((posix.fstat(fd).st_mode & KIND) !== REGULAR) return false;
		posix.ftruncate(fd, 0);
		let end = 0;
		for (const { offset, data } of reader.blocks(true)) {
			if (offset < end || offset + data.length > size) throw new Error("ReadError");
			if (offset !== end) posix.lseek(fd, offset, posix.SEEK_SET);
			for (let written = 0; written < data.length;) written += posix.write(fd, data.subarray(written));
			end = offset + data.length;
		}
		if (size > end) posix.ftruncate(fd, size);
		return true;
	} finally { posix.close(fd); }
}

function extractEntries(reader: ArchiveReader, root: number, filter: ((path: string) => boolean) | undefined): number {
	const f = reader.native;
	let count = 0;
	for (let entry; (entry = reader.next(true));) {
		const parts = normalized(pathString(f.archive_entry_pathname(entry)));
		if (parts === undefined) continue;
		const pathname = parts.join("/");
		if (filter !== undefined && !filter(pathname)) continue;
		const kind = f.archive_entry_filetype(entry);
		try {
			if (kind === DIRECTORY) {
				if (beneath(root, parts, true, pathname, () => true, true)) count++;
			} else if (kind === REGULAR) {
				const perm = f.archive_entry_perm(entry);
				const mode = perm ? perm & 0o777 : 0o644;
				const size = Math.max(0, Number(f.archive_entry_size(entry)));
				if (beneath(root, parts, true, pathname, (dir, name) => writeEntry(reader, dir, name, mode, size), false)) count++;
			} else if (kind === SYMLINK) {
				const target = pathString(f.archive_entry_symlink(entry));
				if (!target || unsafeName(target) || target.split("/").includes("..")) continue;
				if (beneath(root, parts, false, pathname, (dir, name) => {
					callKw(posix.symlink, [target, name, false], { dir_fd: dir });
					return true;
				}, false)) count++;
			}
		} catch (e) {
			if (kind === DIRECTORY || e === blockedLink || hasErrno(e, errno.EEXIST) || hasErrno(e, errno.ENAMETOOLONG)) continue;
			if (filter !== undefined && e instanceof Error && "code" in e && e.code === "EXDEV") continue;
			if (typeof e === "object" && e !== null && "errno" in e && typeof e.errno === "number" && e.errno > 0) {
				throw systemError(e.errno, "open", pathname);
			}
			throw e;
		}
	}
	return count;
}

type ArchiveData = { source: Bytes; level: number };
const invalidInput = "Expected an object, Blob, TypedArray, or ArrayBuffer";

async function produced(data: ArchiveData, level = data.level): Promise<Uint8Array> {
	const bytes = await data.source;
	return level ? gzipSync(bytes, { level, library: "libdeflate" }) : bytes;
}

/** `Bun.write` consumes the backing archive bytes, not the compression configured for `.bytes()`. */
export let archiveBytes: (input: unknown) => Promise<Uint8Array> | undefined;

export class Archive {
	static #get(input: unknown): ArchiveData | undefined {
		return typeof input === "object" && input !== null && #data in input ? input.#data : undefined;
	}

	static #require(input: unknown): ArchiveData {
		const data = Archive.#get(input);
		if (data === undefined) throw codedError("ERR_INVALID_THIS", `Expected this to be instanceof Archive, but received ${describeReceived(input)}`, TypeError);
		return data;
	}

	static {
		archiveBytes = (input: unknown): Promise<Uint8Array> | undefined => {
			const data = Archive.#get(input);
			return data === undefined ? undefined : Promise.resolve(data.source);
		};
	}

	readonly #data: ArchiveData;

	static write(path: string, input: unknown, options?: Fields | null): Promise<void> {
		if (arguments.length < 2) throw invalidArguments("Archive.write requires 2 arguments (path, data)");
		if (typeof path !== "string") throw invalidArguments("Archive.write: first argument must be a string path");
		const level = compression(options);
		const current = Archive.#get(input);
		const data = current ?? { source: source(input, "Expected an object, Blob, TypedArray, ArrayBuffer, or Archive"), level };
		return produced(data, level || data.level).then(bytes => fs.writeFile(path, bytes, { mode: 0o644 }));
	}

	constructor(input: unknown, options?: Fields | null) {
		if (arguments.length === 0) throw invalidArguments("new Archive() requires an argument");
		const level = compression(options);
		this.#data = { source: source(input, invalidInput), level };
	}

	blob(): Promise<Blob> {
		return produced(Archive.#require(this)).then(bytes => createBlob(bytes, ""));
	}

	bytes(): Promise<Uint8Array> {
		const data = Archive.#require(this);
		return produced(data).then(bytes => data.level ? Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength) : Buffer.from(bytes));
	}

	extract(path: string, options?: Fields | null): Promise<number> {
		const data = Archive.#require(this);
		if (typeof path !== "string") throw invalidArguments("Archive.extract requires a path argument");
		if (options != null && typeof options !== "object" && typeof options !== "function") throw invalidArguments("Archive.extract: second argument must be an options object");
		const filter = patternFilter(options?.glob, "Archive.extract");
		return Promise.resolve(data.source).then(async bytes => {
			const reader = new ArchiveReader(bytes, true);
			try {
				await fs.mkdir(path, { recursive: true });
				const fd: number = posix.open(path, posix.O_RDONLY | posix.O_DIRECTORY, 0);
				try { return extractEntries(reader, fd, filter); }
				finally { posix.close(fd); }
			} finally { reader.close(); }
		});
	}

	files(glob?: string | readonly string[] | null): Promise<Map<string, Blob>> {
		const data = Archive.#require(this);
		const filter = patternFilter(glob, "Archive.files");
		return Promise.resolve(data.source).then(bytes => {
			const reader = new ArchiveReader(bytes, false);
			const files = new Map<string, Blob>();
			const f = reader.native;
			const holeLimit = Math.min(1024 * MiB, Math.max(64 * MiB, bytes.byteLength * 1024));
			let holes = 0;
			const hole = (length: number): void => {
				holes += length;
				if (holes > holeLimit) throw new Error("ReadError");
			};
			try {
				for (let entry; (entry = reader.next(false));) {
					if (f.archive_entry_filetype(entry) !== REGULAR) continue;
					const path = pathString(f.archive_entry_pathname(entry));
					if (filter !== undefined && !filter(path)) continue;
					const size = Math.max(0, Number(f.archive_entry_size(entry)));
					if (!Number.isSafeInteger(size)) throw new Error("ReadError");
					let contents: Uint8Array | undefined;
					const grow = (required: number): Uint8Array => {
						if (contents !== undefined && contents.length >= required) return contents;
						const next = new Uint8Array(Math.min(size, Math.max(required, (contents?.length ?? 0) * 2)));
						if (contents !== undefined) next.set(contents);
						return contents = next;
					};
					let end = 0;
					for (const { offset, data: block } of reader.blocks(false)) {
						if (offset < end || offset + block.length > size) throw new Error("ReadError");
						hole(offset - end);
						end = offset + block.length;
						grow(end).set(block, offset);
					}
					hole(size - end);
					files.set(path, createFile(grow(size), path, "", Number(f.archive_entry_mtime(entry)) * 1000));
				}
				return files;
			} finally { reader.close(); }
		});
	}
}

setLength(Archive, 0);
setLength(Archive.write, 2);
setLength(Archive.prototype.extract, 2);
setLength(Archive.prototype.files, 0);
ObjectDefineProperty(Archive, "write", { enumerable: true, configurable: false });
redefineInOrder(Archive.prototype, ["blob", "bytes", "extract", "files"], desc => {
	desc.enumerable = true;
	desc.configurable = false;
});
redefineInOrder(Archive.prototype, ["constructor"], () => {});
ObjectDefineProperty(Archive.prototype, Symbol.toStringTag, { value: "Archive", configurable: true });
