// node:fs — the file system over Python's `posix`: the synchronous API, and the callback
// and promise APIs on top of it.
//
// Errors carry Node's libuv codes and messages (`ENOENT: no such file or directory, open
// 'x'`). Writes to file descriptors 1 and 2 flush Python's `sys.stdout` / `sys.stderr`
// first, so they keep their order with `console.log` and `process.stdout.write`.
//
// The callback and promise functions check their arguments at once (an invalid argument
// throws from a callback function and rejects a promise), then hand each system call to
// the operating system's asynchronous dispatch (`internal:fs` `submit`) and continue when
// its completion arrives on the event loop, which keeps running meanwhile; concurrent
// operations complete in any order. Callbacks run in a `process.nextTick` after the
// operation completes, so an error they throw is uncaught. Both `fs/promises` specifiers
// expose the same functions and file handles as `fs.promises`.

import * as builtins from "py:builtins";
import * as errno from "py:errno";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { directoryEntries, embedded, type EmbeddedStore } from "internal:bun/embedded";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { dirname, resolve as resolvePath } from "node:path";
import { setTimeout as delay } from "node:timers/promises";
import { fileURLToPath } from "node:url";
import { AbortError, codedError, invalidArgType, invalidArgValue, methodNotImplemented, uvException } from "internal:errors";
import { fileFd, readdirSync as readTypedDirectory, realpathSync as canonicalPath, statSync as nativeStat, submit } from "internal:fs";
import { lengthOf, modeOf, ownerId, timestampOf } from "internal:fs/metadata";
import { createTraversal, Dir } from "internal:fs/traversal";
import { openWatch, type PathWatch, watchPath } from "internal:fs/watch";
import * as fdOps from "internal:fs/fd";
import { bindFileMethods, FileHandle, type FileOwner } from "internal:fs/file-handle";
import { streamClasses } from "internal:fs/file-stream";
import { nextTick } from "internal:loop";
import { callKw } from "internal:py";
import { inspect } from "internal:util/inspect";
import { validateAbortSignal, validateBoolean, validateFunction, validateInt32, validateObject, validateUint32 } from "internal:validators";
import { lazyModule } from "internal:pyutil";
import { ObjectAssign, ObjectDefineProperty, ObjectSetPrototypeOf, SymbolFor } from "internal:primordials";

// Python's `os` (about a millisecond and a third of a megabyte of live heap) loads with the
// first call that needs it.
const os: () => Dynamic = lazyModule("os");

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type PathLike = string | Uint8Array | URL;
type Descriptor = number | FileOwner;

const S_IFMT = 0o170000;
const S_IFREG = 0o100000;
const S_IFDIR = 0o040000;
const S_IFCHR = 0o020000;
const S_IFBLK = 0o060000;
const S_IFIFO = 0o010000;
const S_IFLNK = 0o120000;
const S_IFSOCK = 0o140000;

/** libuv's directory entry types. */
const UV_DIRENT_UNKNOWN = 0;
const UV_DIRENT_FILE = 1;
const UV_DIRENT_DIR = 2;
const UV_DIRENT_LINK = 3;
const UV_DIRENT_FIFO = 4;
const UV_DIRENT_SOCKET = 5;
const UV_DIRENT_CHAR = 6;
const UV_DIRENT_BLOCK = 7;

export const constants = {
	F_OK: 0,
	R_OK: 4,
	W_OK: 2,
	X_OK: 1,
	O_RDONLY: posix.O_RDONLY,
	O_WRONLY: posix.O_WRONLY,
	O_RDWR: posix.O_RDWR,
	O_CREAT: posix.O_CREAT,
	O_EXCL: posix.O_EXCL,
	O_TRUNC: posix.O_TRUNC,
	O_APPEND: posix.O_APPEND,
	O_SYNC: posix.O_SYNC,
	O_NOFOLLOW: posix.O_NOFOLLOW,
	O_DIRECTORY: posix.O_DIRECTORY,
	O_NONBLOCK: posix.O_NONBLOCK,
	O_NOCTTY: posix.O_NOCTTY,
	O_DSYNC: posix.O_DSYNC,
	...(sys.platform === "darwin" ? { O_SYMLINK: posix.O_SYMLINK } : {}),
	...(sys.platform === "linux" ? { O_DIRECT: posix.O_DIRECT, O_NOATIME: posix.O_NOATIME } : {}),
	UV_DIRENT_UNKNOWN,
	UV_DIRENT_FILE,
	UV_DIRENT_DIR,
	UV_DIRENT_LINK,
	UV_DIRENT_FIFO,
	UV_DIRENT_SOCKET,
	UV_DIRENT_CHAR,
	UV_DIRENT_BLOCK,
	UV_FS_O_FILEMAP: 0,
	UV_FS_SYMLINK_DIR: 1,
	UV_FS_SYMLINK_JUNCTION: 2,
	S_IRWXU: 0o700,
	S_IRUSR: 0o400,
	S_IWUSR: 0o200,
	S_IXUSR: 0o100,
	S_IRWXG: 0o070,
	S_IRGRP: 0o040,
	S_IWGRP: 0o020,
	S_IXGRP: 0o010,
	S_IRWXO: 0o007,
	S_IROTH: 0o004,
	S_IWOTH: 0o002,
	S_IXOTH: 0o001,
	EXTENSIONLESS_FORMAT_JAVASCRIPT: 0,
	EXTENSIONLESS_FORMAT_WASM: 1,
	UV_FS_COPYFILE_EXCL: 1,
	UV_FS_COPYFILE_FICLONE: 2,
	UV_FS_COPYFILE_FICLONE_FORCE: 4,
	S_IFMT,
	S_IFREG,
	S_IFDIR,
	S_IFCHR,
	S_IFBLK,
	S_IFIFO,
	S_IFLNK,
	S_IFSOCK,
	COPYFILE_EXCL: 1,
	COPYFILE_FICLONE: 2,
	COPYFILE_FICLONE_FORCE: 4,
};

ObjectSetPrototypeOf(constants, null);

export const F_OK = 0;
export const R_OK = 4;
export const W_OK = 2;
export const X_OK = 1;

/** The file name a path argument names (`name` is the argument's name in errors). */
function toPath(path: Dynamic, name = "path"): string {
	let text: string;
	if (typeof path === "string") {
		text = path;
	} else if (path instanceof Uint8Array) {
		text = os().fsdecode(builtins.bytes(path));
	} else if (path !== null && typeof path === "object" && typeof path.href === "string") {
		text = fileURLToPath(path);
	} else {
		throw invalidArgType(name, ["string", "Buffer", "URL"], path);
	}
	if (text.includes("\u0000")) {
		throw codedError(
			"ERR_INVALID_ARG_VALUE",
			`The argument '${name}' must be a string, Uint8Array, or URL without null bytes. Received ${inspect(text)}`,
			TypeError,
		);
	}
	return text;
}

/** `options` (an encoding string or an object) over `defaults`. */
function optionsOf(options: Dynamic, defaults: Dynamic): Dynamic {
	if (options === undefined || options === null || typeof options === "function") return defaults;
	if (typeof options === "string") return { ...defaults, encoding: options };
	if (typeof options !== "object") throw invalidArgType("options", ["string", "Object"], options);
	return { ...defaults, ...options };
}

/** Node's `stringToFlags`: `open(2)` flags of a flag string (`"r"`, `"w+"`, `"ax"`, …) or number. */
function flagsOf(flags: Dynamic, fallback: string): number {
	if (flags === undefined || flags === null) flags = fallback;
	if (typeof flags === "number") return flags;
	const { O_RDONLY, O_WRONLY, O_RDWR, O_CREAT, O_EXCL, O_TRUNC, O_APPEND, O_SYNC } = posix;
	switch (flags) {
		case "r":
			return O_RDONLY;
		case "rs":
		case "sr":
			return O_RDONLY | O_SYNC;
		case "r+":
			return O_RDWR;
		case "rs+":
		case "sr+":
			return O_RDWR | O_SYNC;
		case "w":
			return O_TRUNC | O_CREAT | O_WRONLY;
		case "wx":
		case "xw":
			return O_TRUNC | O_CREAT | O_WRONLY | O_EXCL;
		case "w+":
			return O_TRUNC | O_CREAT | O_RDWR;
		case "wx+":
		case "xw+":
			return O_TRUNC | O_CREAT | O_RDWR | O_EXCL;
		case "a":
			return O_APPEND | O_CREAT | O_WRONLY;
		case "ax":
		case "xa":
			return O_APPEND | O_CREAT | O_WRONLY | O_EXCL;
		case "as":
		case "sa":
			return O_APPEND | O_CREAT | O_WRONLY | O_SYNC;
		case "a+":
			return O_APPEND | O_CREAT | O_RDWR;
		case "ax+":
		case "xa+":
			return O_APPEND | O_CREAT | O_RDWR | O_EXCL;
		case "as+":
		case "sa+":
			return O_APPEND | O_CREAT | O_RDWR | O_SYNC;
		default:
			throw codedError("ERR_INVALID_ARG_VALUE", `The argument 'flags' is invalid. Received ${inspect(flags)}`, TypeError);
	}
}

function isFd(file: Dynamic): boolean {
	return typeof file === "number";
}

function validateFd(fd: number): void {
	validateInt32(fd, "fd", 0);
}

/** Flushes the Python stream that shares file descriptor `fd` (stdout or stderr). */
function flushStdio(fd: number): void {
	const stream = fd === 1 ? sys.stdout : fd === 2 ? sys.stderr : null;
	if (stream !== null && stream !== undefined) stream.flush();
}

/** The bytes of `data` (a string in `encoding`, or a Buffer, typed array or DataView) as a Uint8Array. */
function bytesOf(data: Dynamic, encoding: Dynamic, name = "data"): Uint8Array {
	if (typeof data === "string") return Buffer.from(data, encoding ?? "utf8");
	if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
	throw invalidArgType(name, ["string", "Buffer", "TypedArray", "DataView"], data);
}

/** Writes all of `bytes` to `fd`. */
function writeAll(fd: number, bytes: Uint8Array): void {
	flushStdio(fd);
	let offset = 0;
	while (offset < bytes.length) offset += posix.write(fd, offset === 0 ? bytes : bytes.subarray(offset));
}

/** Reads `fd` to its end as Python `bytes`. */
function readAll(fd: number): Dynamic {
	const size = posix.fstat(fd).st_size;
	const chunks: Dynamic[] = [];
	for (;;) {
		const chunk = posix.read(fd, size > 0 ? size : 65536);
		if (builtins.len(chunk) === 0) break;
		chunks.push(chunk);
	}
	return chunks.length === 1 ? chunks[0] : builtins.bytes().join(chunks);
}

/** Python `bytes` as a string in `encoding`, or as a Buffer (`null` / `"buffer"`). */
function decode(bytes: Dynamic, encoding: Dynamic): Dynamic {
	if (encoding === undefined || encoding === null || encoding === "buffer") return new Buffer(bytes);
	if (encoding === "utf8" || encoding === "utf-8") return bytes.decode("utf-8", "replace");
	return new Buffer(bytes).toString(encoding);
}

function openFd(path: string, flags: number, mode: number): number {
	try {
		return posix.open(path, flags, mode);
	} catch (e) {
		return uvException(e, "open", path);
	}
}

export function openSync(path: PathLike, flags?: Dynamic, mode = 0o666): number {
	return openFd(toPath(path), flagsOf(flags, "r"), mode);
}

export function closeSync(fd: number): void {
	validateFd(fd);
	try {
		posix.close(fd);
	} catch (e) {
		uvException(e, "close");
	}
}

/** `readFile` options: `encoding` (validated; `null` or `"buffer"` reads a Buffer) and `flag`. */
function readFileOptions(options: Dynamic): Dynamic {
	const resolved = optionsOf(options, { encoding: null, flag: "r" });
	const encoding = resolved.encoding;
	if (encoding != null && encoding !== "buffer" && !Buffer.isEncoding(encoding)) {
		throw codedError("ERR_INVALID_ARG_VALUE", `The argument 'encoding' is invalid encoding. Received ${inspect(encoding)}`, TypeError);
	}
	return resolved;
}

export function readFileSync(file: PathLike | number, options?: Dynamic): Dynamic {
	const { encoding, flag } = readFileOptions(options);
	const path = isFd(file) ? undefined : toPath(file);
	const asset = path === undefined ? undefined : embedded?.get(path);
	if (asset) return readEmbedded(asset, encoding);
	if (path !== undefined && directoryEntries(path)) uvException(builtins.OSError(errno.EISDIR, "Is a directory"), "read", path);
	const fd = path === undefined ? file as number : openFd(path, flagsOf(flag, "r"), 0o666);
	try {
		return decode(readAll(fd), encoding);
	} catch (e) {
		return uvException(e, "read");
	} finally {
		if (!isFd(file)) posix.close(fd);
	}
}

function readEmbedded(asset: EmbeddedStore, encoding: Dynamic): string | Buffer {
	const bytes = asset.readSync(0, asset.size);
	const buffer = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);
	return encoding == null || encoding === "buffer" ? buffer : buffer.toString(encoding);
}

export function writeFileSync(file: PathLike | number, data: Dynamic, options?: Dynamic): void {
	writeFileWithFlag(file, data, options, "w");
}

function writeFileWithFlag(file: PathLike | number, data: Dynamic, options: Dynamic, fallback: "w" | "a"): void {
	const { encoding, flag, mode } = optionsOf(options, { encoding: "utf8", flag: fallback, mode: 0o666 });
	const bytes = bytesOf(data, encoding);
	const fd = isFd(file) ? (file as number) : openFd(toPath(file), flagsOf(flag, fallback), mode);
	try {
		writeAll(fd, bytes);
	} catch (e) {
		uvException(e, "write");
	} finally {
		if (!isFd(file)) posix.close(fd);
	}
}

export function appendFileSync(file: PathLike | number, data: Dynamic, options?: Dynamic): void {
	writeFileWithFlag(file, data, options, "a");
}

/** `writeSync(fd, buffer[, offset[, length[, position]]])` or `writeSync(fd, string[, position[, encoding]])`. */
export function writeSync(fd: number, data: Dynamic, offsetOrPosition?: Dynamic, lengthOrEncoding?: Dynamic, position?: Dynamic): number {
	validateFd(fd);
	let bytes: Uint8Array;
	let at: Dynamic;
	if (typeof data === "string") {
		bytes = bytesOf(data, typeof lengthOrEncoding === "string" ? lengthOrEncoding : "utf8");
		at = offsetOrPosition;
	} else {
		const view = bytesOf(data, undefined, "buffer");
		const offset = offsetOrPosition ?? 0;
		const length = typeof lengthOrEncoding === "number" ? lengthOrEncoding : view.length - offset;
		bytes = view.subarray(offset, offset + length);
		at = position;
	}
	flushStdio(fd);
	try {
		return typeof at === "number" ? posix.pwrite(fd, bytes, at) : posix.write(fd, bytes);
	} catch (e) {
		return uvException(e, "write");
	}
}

/** Reads into `buffer[offset, offset + length)` from `position` (current when null); returns the count. */
export function readSync(fd: number, buffer: Dynamic, offsetOrOptions?: Dynamic, length?: number, position?: Dynamic): number {
	validateFd(fd);
	let offset = offsetOrOptions ?? 0;
	if (typeof offsetOrOptions === "object" && offsetOrOptions !== null) {
		offset = offsetOrOptions.offset ?? 0;
		length = offsetOrOptions.length;
		position = offsetOrOptions.position;
	}
	const view = bytesOf(buffer, undefined, "buffer");
	const count = length ?? view.length - offset;
	let chunk: Dynamic;
	try {
		chunk = typeof position === "number" || typeof position === "bigint"
			? posix.pread(fd, count, Number(position))
			: posix.read(fd, count);
	} catch (e) {
		return uvException(e, "read");
	}
	view.set(new Uint8Array(chunk), offset);
	return builtins.len(chunk);
}

export function existsSync(path: PathLike): boolean {
	try {
		const file = toPath(path);
		if (embedded?.has(file) || directoryEntries(file)) return true;
		posix.stat(file);
		return true;
	} catch {
		return false;
	}
}

export function accessSync(path: PathLike, mode = F_OK): void {
	const file = toPath(path);
	if (embedded?.has(file) || directoryEntries(file)) {
		if ((mode & (directoryEntries(file) ? W_OK : ~R_OK)) === 0) return;
		uvException(builtins.OSError(errno.EACCES, "Permission denied"), "access", file);
	}
	if (posix.access(file, mode)) return;
	try {
		posix.stat(file);
	} catch (e) {
		uvException(e, "access", file);
	}
	uvException(builtins.OSError(errno.EACCES, "Permission denied"), "access", file);
}

const kType = Symbol("type");

function direntType(mode: number): number {
	switch (mode & S_IFMT) {
		case S_IFREG:
			return UV_DIRENT_FILE;
		case S_IFDIR:
			return UV_DIRENT_DIR;
		case S_IFLNK:
			return UV_DIRENT_LINK;
		case S_IFIFO:
			return UV_DIRENT_FIFO;
		case S_IFSOCK:
			return UV_DIRENT_SOCKET;
		case S_IFCHR:
			return UV_DIRENT_CHAR;
		case S_IFBLK:
			return UV_DIRENT_BLOCK;
		default:
			return UV_DIRENT_UNKNOWN;
	}
}

/** A directory entry with the containing path and the type reported by the filesystem. */
export class Dirent {
	name: Dynamic;
	path: string;
	parentPath: string;
	constructor(name: Dynamic, type: number, parentPath: string) {
		this.name = name;
		this.path = this.parentPath = parentPath;
		(this as Dynamic)[kType] = type;
	}
	isFile(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_FILE;
	}
	isDirectory(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_DIR;
	}
	isSymbolicLink(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_LINK;
	}
	isFIFO(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_FIFO;
	}
	isSocket(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_SOCKET;
	}
	isCharacterDevice(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_CHAR;
	}
	isBlockDevice(): boolean {
		return (this as Dynamic)[kType] === UV_DIRENT_BLOCK;
	}
}

/** A single directory in libuv order; names alone never require type information. */
function listDirectory(dir: string, typed: boolean): Dynamic[] {
	const entries = directoryEntries(dir);
	if (entries) return typed ? entries : entries.map(([name]) => name);
	try {
		return typed ? readTypedDirectory(dir) : builtins.sorted(posix.listdir(dir));
	} catch (e) {
		return uvException(e, "scandir", dir);
	}
}

export function readdirSync(path: PathLike, options?: Dynamic): Dynamic[] {
	const { encoding, withFileTypes, recursive } = optionsOf(options, { encoding: "utf8", withFileTypes: false, recursive: false });
	const root = toPath(path);
	const result: Dynamic[] = [];
	if (!withFileTypes && !recursive) {
		for (const name of listDirectory(root, false)) result.push(encoding === "buffer" ? Buffer.from(name) : name);
		return result;
	}
	const pending = [""];
	for (let next = 0; next < pending.length; next++) {
		const relative = pending[next];
		const dir = relative === "" ? root : os().path.join(root, relative);
		for (const [name, mode] of listDirectory(dir, true)) {
			const entry = relative === "" ? name : os().path.join(relative, name);
			const type = direntType(mode);
			if (recursive && type === UV_DIRENT_DIR) pending.push(entry);
			const shown = encoding === "buffer" ? Buffer.from(withFileTypes ? name : entry) : withFileTypes ? name : entry;
			result.push(withFileTypes ? new Dirent(shown, type, dir) : shown);
		}
	}
	return result;
}

/** Shared metadata fields and predicates; only the representation of the numbers changes. */
class StatsFields<N extends number | bigint> {
	dev: N;
	mode: N;
	nlink: N;
	uid: N;
	gid: N;
	rdev: N;
	blksize: N;
	ino: N;
	size: N;
	blocks: N;
	atimeMs: N;
	mtimeMs: N;
	ctimeMs: N;
	birthtimeMs: N;

	constructor(st: Dynamic, convert: (value: number) => N) {
		this.dev = convert(st.st_dev);
		this.mode = convert(st.st_mode);
		this.nlink = convert(st.st_nlink);
		this.uid = convert(st.st_uid);
		this.gid = convert(st.st_gid);
		this.rdev = convert(st.st_rdev);
		this.blksize = convert(st.st_blksize);
		this.ino = convert(st.st_ino);
		this.size = convert(st.st_size);
		this.blocks = convert(st.st_blocks);
	}

	get atime(): Date {
		return new Date(Number(this.atimeMs));
	}
	get mtime(): Date {
		return new Date(Number(this.mtimeMs));
	}
	get ctime(): Date {
		return new Date(Number(this.ctimeMs));
	}
	get birthtime(): Date {
		return new Date(Number(this.birthtimeMs));
	}
	isFile(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFREG;
	}
	isDirectory(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFDIR;
	}
	isSymbolicLink(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFLNK;
	}
	isFIFO(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFIFO;
	}
	isSocket(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFSOCK;
	}
	isCharacterDevice(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFCHR;
	}
	isBlockDevice(): boolean {
		return (Number(this.mode) & S_IFMT) === S_IFBLK;
	}
}

/** Numeric file metadata with millisecond timestamps. */
export class Stats extends StatsFields<number> {
	constructor(st: Dynamic) {
		super(st, Number);
		this.atimeMs = st.st_atime_ns / 1e6;
		this.mtimeMs = st.st_mtime_ns / 1e6;
		this.ctimeMs = st.st_ctime_ns / 1e6;
		this.birthtimeMs = st.st_birthtime == null ? this.ctimeMs : st.st_birthtime * 1000;
	}
}

class BigIntStats extends StatsFields<bigint> {
	atimeNs: bigint;
	mtimeNs: bigint;
	ctimeNs: bigint;
	birthtimeNs: bigint;

	constructor(st: Dynamic) {
		super(st, BigInt);
		this.atimeNs = BigInt(st.st_atime_ns);
		this.mtimeNs = BigInt(st.st_mtime_ns);
		this.ctimeNs = BigInt(st.st_ctime_ns);
		this.birthtimeNs = BigInt(st.st_birthtime_ns ?? st.st_ctime_ns);
		this.atimeMs = this.atimeNs / 1000000n;
		this.mtimeMs = this.mtimeNs / 1000000n;
		this.ctimeMs = this.ctimeNs / 1000000n;
		this.birthtimeMs = this.birthtimeNs / 1000000n;
	}
}
function embeddedStat(asset?: EmbeddedStore) {
	return { st_dev: 0, st_ino: 0, st_mode: asset ? S_IFREG | 0o644 : S_IFDIR | 0o755, st_nlink: 0, st_uid: 0, st_gid: 0, st_rdev: 0,
		st_size: asset?.size ?? 0, st_blksize: 0, st_blocks: 0, st_atime_ns: 0, st_mtime_ns: 0, st_ctime_ns: 0 };
}

/** `stat`/`lstat` of `path`; with `throwIfNoEntry: false` a missing entry is `undefined`. */
function statWith(syscall: "stat" | "lstat", path: PathLike, options?: Dynamic): Stats | undefined {
	const file = toPath(path);
	const asset = embedded?.get(file);
	if (asset || directoryEntries(file)) return new Stats(embeddedStat(asset));
	try {
		return new Stats(nativeStat(file, syscall === "stat"));
	} catch (e) {
		if (options?.throwIfNoEntry === false && e instanceof builtins.FileNotFoundError) return undefined;
		return uvException(e, syscall, file);
	}
}

export function statSync(path: PathLike, options?: Dynamic): Stats | undefined {
	return statWith("stat", path, options);
}

export function lstatSync(path: PathLike, options?: Dynamic): Stats | undefined {
	return statWith("lstat", path, options);
}

export function fstatSync(fd: number): Stats {
	validateFd(fd);
	try {
		return new Stats(nativeStat(fd, false));
	} catch (e) {
		return uvException(e, "fstat");
	}
}

const TEMP_ALPHABET = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789";

function pathEncoding(options: Dynamic): string {
	const encoding = (typeof options === "string" ? options : options?.encoding) ?? "utf8";
	if (encoding !== "buffer" && !Buffer.isEncoding(encoding)) {
		throw codedError("ERR_INVALID_ARG_VALUE", `encoding '${encoding}' is an invalid encoding`, TypeError);
	}
	return encoding;
}

function tempName(prefix: string): string {
	// Reject the last eight byte values so all 62 filename characters are equiprobable.
	let suffix = "";
	for (;;) {
		for (const byte of posix.urandom(8)) {
			if (byte < 248) suffix += TEMP_ALPHABET[byte % 62];
			if (suffix.length === 6) return prefix + suffix;
		}
	}
}

function encodedPath(path: string, encoding: string): string | Buffer {
	if (encoding === "utf8" || encoding === "utf-8") return path;
	const bytes = new Buffer(os().fsencode(path));
	return encoding === "buffer" ? bytes : bytes.toString(encoding);
}

/** Atomically creates a private directory at `prefix` followed by six random characters. */
export function mkdtempSync(prefix: PathLike, options?: Dynamic): string | Buffer {
	const path = toPath(prefix, "prefix");
	const encoding = pathEncoding(options);
	for (;;) {
		const dir = tempName(path);
		try { posix.mkdir(dir, 0o700); }
		catch (error) {
			if (error instanceof builtins.FileExistsError) continue;
			return uvException(error, "mkdtemp", dir);
		}
		return encodedPath(dir, encoding);
	}
}

/** `mkdir` options (a mode number or octal string, or `{ recursive, mode }`): `recursive` and the numeric mode. */
function mkdirOptions(options: Dynamic): { recursive: boolean; permissions: number } {
	const { recursive = false, mode } = typeof options === "number" || typeof options === "string"
		? { recursive: false, mode: options }
		: optionsOf(options, { recursive: false, mode: 0o777 });
	validateBoolean(recursive, "options.recursive");
	return { recursive, permissions: modeOf(mode ?? 0o777) & 0o7777 };
}

/** `mkdir`; with `recursive` it creates missing parents and returns the first directory it created. */
export function mkdirSync(path: PathLike, options?: Dynamic): string | undefined {
	const { recursive, permissions } = mkdirOptions(options);
	const dir = toPath(path);
	if (!recursive) {
		try {
			posix.mkdir(dir, permissions);
		} catch (e) {
			uvException(e, "mkdir", dir);
		}
		return undefined;
	}
	const target = os().path.abspath(dir);
	const missing: string[] = [];
	for (let current = target; !os().path.lexists(current); current = os().path.dirname(current)) missing.push(current);
	if (missing.length === 0) {
		if (os().path.isdir(target)) return undefined;
		uvException(builtins.OSError(errno.EEXIST, "File exists"), "mkdir", dir);
	}
	for (let index = missing.length - 1; index >= 0; index--) {
		try {
			posix.mkdir(missing[index], permissions);
		} catch (e) {
			uvException(e, "mkdir", dir);
		}
	}
	return missing[missing.length - 1];
}

export function unlinkSync(path: PathLike): void {
	const file = toPath(path);
	try {
		posix.unlink(file);
	} catch (e) {
		uvException(e, "unlink", file);
	}
}

export function rmdirSync(path: PathLike): void {
	const dir = toPath(path);
	try {
		posix.rmdir(dir);
	} catch (e) {
		uvException(e, "rmdir", dir);
	}
}

/** `rm`'s ERR_FS_EISDIR for a directory without `recursive`. */
function rmDirectoryError(file: string): Error {
	const err: Dynamic = new Error(`Path is a directory: rm returned EISDIR (is a directory) ${file}`);
	err.name = "SystemError";
	err.code = "ERR_FS_EISDIR";
	err.errno = errno.EISDIR;
	err.syscall = "rm";
	err.path = file;
	return err;
}

/** `rm`: a file, or with `recursive` a directory tree; `force` ignores a missing path. */
export function rmSync(path: PathLike, options?: Dynamic): void {
	const { recursive, force } = optionsOf(options, { recursive: false, force: false });
	const file = toPath(path);
	let st: Dynamic;
	try {
		st = posix.lstat(file);
	} catch (e) {
		if (force && e instanceof builtins.FileNotFoundError) return;
		uvException(e, "rm", file);
	}
	if ((st.st_mode & S_IFMT) !== S_IFDIR) {
		unlinkSync(file);
		return;
	}
	if (!recursive) throw rmDirectoryError(file);
	try {
		builtins.__import__("shutil").rmtree(file);
	} catch (e) {
		uvException(e, "rm", file);
	}
}

export function renameSync(oldPath: PathLike, newPath: PathLike): void {
	const from = toPath(oldPath, "oldPath");
	const to = toPath(newPath, "newPath");
	try {
		posix.rename(from, to);
	} catch (e) {
		uvException(e, "rename", from, to);
	}
}

export function copyFileSync(src: PathLike, dest: PathLike, mode = 0): void {
	const from = toPath(src, "src");
	const to = toPath(dest, "dest");
	if (mode & constants.COPYFILE_EXCL && os().path.lexists(to)) {
		uvException(builtins.OSError(errno.EEXIST, "File exists"), "copyfile", from, to);
	}
	try {
		builtins.__import__("shutil").copyfile(from, to);
	} catch (e) {
		uvException(e, "copyfile", from, to);
	}
}

/** `os.path.abspath(file)`. A path already absolute and normal is its own, which spares the
 * common call importing Python's `os`. */
function absolutePath(file: Dynamic): Dynamic {
	if (typeof file === "string" && file.startsWith("/") && !file.includes("/.") && !file.includes("//") && (file.length === 1 || !file.endsWith("/"))) {
		return file;
	}
	return os().path.abspath(file);
}

function resolvePathSync(path: PathLike, options: Dynamic, native: boolean): string | Buffer {
	const file = toPath(path);
	const encoding = pathEncoding(options);
	try {
		// The regular API folds ".." before following links; .native passes the original path to the OS.
		return encodedPath(canonicalPath(native ? file : absolutePath(file)), encoding);
	} catch (e) {
		return uvException(e, native ? "realpath" : "lstat", file || undefined);
	}
}

export function realpathSync(path: PathLike, options?: Dynamic): string | Buffer {
	return resolvePathSync(path, options, false);
}

realpathSync.native = function realpathNativeSync(path: PathLike, options?: Dynamic): string | Buffer {
	return resolvePathSync(path, options, true);
};

export function readlinkSync(path: PathLike): string {
	const file = toPath(path);
	try {
		return posix.readlink(file);
	} catch (e) {
		return uvException(e, "readlink", file);
	}
}

export function symlinkSync(target: PathLike, path: PathLike): void {
	const from = toPath(target, "target");
	const to = toPath(path);
	try {
		posix.symlink(from, to);
	} catch (e) {
		uvException(e, "symlink", from, to);
	}
}

export function chmodSync(path: PathLike, mode: number | string): void {
	const file = toPath(path);
	try {
		posix.chmod(file, typeof mode === "string" ? Number.parseInt(mode, 8) : mode);
	} catch (e) {
		uvException(e, "chmod", file);
	}
}

export function truncateSync(path: PathLike, length = 0): void {
	const file = toPath(path);
	try {
		posix.truncate(file, length);
	} catch (e) {
		uvException(e, "open", file);
	}
}

/**
 * Applies `atime`/`mtime` to a path or descriptor. `utime` follows symlinks, `lutime` does
 * not, and `futime` is the descriptor form; the three share libuv's syscall names in errors.
 */
function setTimes(file: string | number, atime: unknown, mtime: unknown, syscall: "utime" | "lutime" | "futime"): void {
	const times = builtins.tuple([timestampOf(atime, "time"), timestampOf(mtime, "time")]);
	try {
		if (syscall === "lutime") callKw(posix.utime, [file, times], { follow_symlinks: false });
		else posix.utime(file, times);
	} catch (e) {
		uvException(e, syscall, typeof file === "string" ? file : undefined);
	}
}

/** Changes the timestamps of the object `path` refers to. */
export function utimesSync(path: PathLike, atime: unknown, mtime: unknown): void {
	setTimes(toPath(path), atime, mtime, "utime");
}

/** Changes the timestamps of the symbolic link `path` itself. */
export function lutimesSync(path: PathLike, atime: unknown, mtime: unknown): void {
	setTimes(toPath(path), atime, mtime, "lutime");
}

/** Changes the timestamps of the object the descriptor `fd` refers to. */
export function futimesSync(fd: number, atime: unknown, mtime: unknown): void {
	validateFd(fd);
	setTimes(fd, atime, mtime, "futime");
}

// The asynchronous API. Each `…Async` function checks and normalizes its arguments before
// it returns (so invalid arguments throw), then queues its system calls with `submit` and
// continues when their completions arrive; the forms below share them.

/** Opens `path`, runs `use(fd)`, then closes the descriptor, also when `use` fails. */
async function withFile<T>(path: string, flags: number, mode: number, use: (fd: number) => Promise<T>): Promise<T> {
	const fd: number = await submit("open", path, flags, mode).catch((e: unknown) => uvException(e, "open", path));
	let result: T;
	try {
		result = await use(fd);
	} catch (e) {
		await submit("close", fd).catch(() => undefined);
		throw e;
	}
	await submit("close", fd).catch((e: unknown) => uvException(e, "close"));
	return result;
}

/** Keep a handle's native owner in the submitted request, not just its reusable fd number. */
function isDescriptor(file: PathLike | Descriptor): file is Descriptor {
	return typeof file === "number" || (file != null && typeof file === "object" && fileFd(file) !== undefined);
}

function checkAborted(signal?: AbortSignal): void {
	if (signal?.aborted) throw new AbortError(undefined, { cause: signal.reason });
}

function readFileAsync(file: PathLike | Descriptor, options?: Dynamic): Promise<Dynamic> {
	const { encoding, flag, signal } = readFileOptions(options);
	validateAbortSignal(signal, "options.signal");
	checkAborted(signal);
	const read = (fd: Descriptor) => {
		checkAborted(signal);
		return submit("readAll", fd).catch((e: unknown) => uvException(e, "read"));
	};
	if (typeof file === "number") validateFd(file);
	const path = isDescriptor(file) ? undefined : toPath(file);
	const asset = path === undefined ? undefined : embedded?.get(path);
	if (asset) return Promise.resolve(readEmbedded(asset, encoding));
	if (path !== undefined && directoryEntries(path)) uvException(builtins.OSError(errno.EISDIR, "Is a directory"), "read", path);
	const pending = path === undefined ? read(file as Descriptor) : withFile(path, flagsOf(flag, "r"), 0o666, read);
	return pending.then((bytes: Dynamic) => {
		checkAborted(signal);
		return decode(bytes, encoding);
	});
}

function writeFileAsync(file: PathLike | number, data: Dynamic, options?: Dynamic, fallback: "w" | "a" = "w"): Promise<void> {
	if (typeof data !== "string" && !ArrayBuffer.isView(data)) throw invalidArgType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
	return writeFileDataAsync(file, data, options, fallback);
}

/** Promise writes consume iterable chunks on demand, keeping the descriptor until the last syscall settles. */
function writeFileDataAsync(file: PathLike | Descriptor, data: Dynamic, options?: Dynamic, fallback: "w" | "a" = "w"): Promise<void> {
	const { encoding, flag, mode, signal, flush } = optionsOf(options, { encoding: "utf8", flag: fallback, mode: 0o666, flush: false });
	validateAbortSignal(signal, "options.signal");
	checkAborted(signal);
	if (flush != null) validateBoolean(flush, "options.flush");
	if (encoding != null && !Buffer.isEncoding(encoding)) throw codedError("ERR_INVALID_ARG_VALUE", `encoding '${encoding}' is an invalid encoding`, TypeError);
	const iterable = typeof data !== "string" && !ArrayBuffer.isView(data)
		&& (typeof data?.[Symbol.asyncIterator] === "function" || typeof data?.[Symbol.iterator] === "function");
	const bytes = iterable ? undefined : bytesOf(data, encoding);
	const write = async (fd: Descriptor): Promise<void> => {
		const send = (chunk: Uint8Array) => submit("writeAll", fd, chunk).catch((e: unknown) => uvException(e, "write"));
		checkAborted(signal);
		if (bytes !== undefined) {
			await send(bytes);
		} else {
			for await (const chunk of data) {
				checkAborted(signal);
				await send(bytesOf(chunk, encoding));
			}
		}
		checkAborted(signal);
		if (flush) await submit("fsync", fd).catch((e: unknown) => uvException(e, "fsync"));
	};
	if (!isDescriptor(file)) return withFile(toPath(file), flagsOf(flag, fallback), modeOf(mode ?? 0o666) & 0o7777, write);
	const fd = typeof file === "number" ? file : fileFd(file);
	validateFd(fd);
	flushStdio(fd);
	return write(file);
}

function appendFileAsync(file: PathLike | number, data: Dynamic, options?: Dynamic): Promise<void> {
	return writeFileAsync(file, data, options, "a");
}

function readdirAsync(path: PathLike, options?: Dynamic): Promise<Dynamic[]> {
	const { withFileTypes = false, recursive = false } = optionsOf(options, {});
	validateBoolean(recursive, "options.recursive");
	validateBoolean(withFileTypes, "options.withFileTypes");
	return scanTree(toPath(path), pathEncoding(options), withFileTypes, recursive);
}

/** The entries `readdirSync(root, …)` returns, in its order (breadth first when `recursive`). */
async function scanTree(root: string, encoding: Dynamic, withFileTypes: boolean, recursive: boolean): Promise<Dynamic[]> {
	const result: Dynamic[] = [];
	const pending = [""];
	for (let next = 0; next < pending.length; next++) {
		const relative = pending[next];
		const dir = relative === "" ? root : os().path.join(root, relative);
		const entries: Dynamic = directoryEntries(dir) ?? await submit("readdir", dir).catch((e: unknown) => uvException(e, "scandir", dir));
		for (const [name, mode] of entries) {
			const entry = relative === "" ? name : os().path.join(relative, name);
			const type = withFileTypes || recursive ? direntType(mode) : UV_DIRENT_UNKNOWN;
			if (recursive && type === UV_DIRENT_DIR) pending.push(entry);
			const shown = encodedPath(withFileTypes ? name : entry, encoding);
			result.push(withFileTypes ? new Dirent(shown, type, dir) : shown);
		}
	}
	return result;
}

function statBigInt(options?: Dynamic): boolean {
	const value = options?.bigint;
	if (value === undefined) return false;
	validateBoolean(value, "options.bigint");
	return value;
}
function statFile(file: string, follow: boolean, options?: Dynamic): Promise<Stats | BigIntStats | undefined> {
	const bigint = statBigInt(options);
	const required = options?.throwIfNoEntry;
	if (required !== undefined) validateBoolean(required, "options.throwIfNoEntry");
	const asset = embedded?.get(file);
	if (asset || directoryEntries(file)) {
		const st = embeddedStat(asset);
		return Promise.resolve(bigint ? new BigIntStats(st) : new Stats(st));
	}
	return submit("stat", file, follow).then(
		(st: Dynamic) => bigint ? new BigIntStats(st) : new Stats(st),
		(e: unknown) => {
			if (required === false && e instanceof builtins.FileNotFoundError) return undefined;
			return uvException(e, follow ? "stat" : "lstat", file);
		},
	);
}

function statAsync(path: PathLike, options?: Dynamic): Promise<Stats | BigIntStats | undefined> {
	return statFile(toPath(path), true, options);
}

function lstatAsync(path: PathLike, options?: Dynamic): Promise<Stats | BigIntStats | undefined> {
	return statFile(toPath(path), false, options);
}

function fstatAsync(fd: Descriptor, options?: Dynamic): Promise<Stats | BigIntStats> {
	validateFd(typeof fd === "number" ? fd : fileFd(fd));
	const bigint = statBigInt(options);
	return submit("stat", fd, true).then(
		(st: Dynamic) => bigint ? new BigIntStats(st) : new Stats(st),
		(e: unknown) => uvException(e, "fstat"),
	);
}

async function mkdtempAsync(prefix: PathLike, options?: Dynamic): Promise<string | Buffer> {
	const path = toPath(prefix, "prefix");
	const encoding = pathEncoding(options);
	for (;;) {
		const dir = tempName(path);
		try { await submit("mkdir", dir, 0o700); }
		catch (error) {
			if (error instanceof builtins.FileExistsError) continue;
			return uvException(error, "mkdtemp", dir);
		}
		return encodedPath(dir, encoding);
	}
}

function mkdirAsync(path: PathLike, options?: Dynamic): Promise<string | undefined> {
	const { recursive, permissions } = mkdirOptions(options);
	const dir = toPath(path);
	if (!recursive) return submit("mkdir", dir, permissions).catch((e: unknown) => uvException(e, "mkdir", dir));
	return makeTree(dir, permissions);
}

/** Retry a missing child after its parent; a racing creator does not count as our first creation. */
async function makeTree(dir: string, permissions: number): Promise<string | undefined> {
	const pending = [dir];
	let first: string | undefined;
	while (pending.length > 0) {
		const target = pending.pop()!;
		try {
			await submit("mkdir", target, permissions);
			first ??= target;
		} catch (e) {
			if (e instanceof builtins.FileNotFoundError) {
				const parent = dirname(target);
				if (target !== "" && parent !== target) {
					pending.push(target, parent);
					continue;
				}
			} else if (e instanceof builtins.FileExistsError) {
				const st = await submit("stat", target, true).catch(() => undefined);
				if (st && (st.st_mode & S_IFMT) === S_IFDIR) continue;
			}
			return uvException(e, "mkdir", dir);
		}
	}
	return first;
}

function unlinkAsync(path: PathLike): Promise<void> {
	const file = toPath(path);
	return submit("unlink", file).catch((e: unknown) => uvException(e, "unlink", file));
}

function rmdirAsync(path: PathLike, options?: Dynamic): Promise<void> {
	const dir = toPath(path);
	const recursive = options?.recursive;
	if (recursive !== undefined) validateBoolean(recursive, "options.recursive");
	if (recursive) return removeTree(dir, options, false);
	return submit("rmdir", dir).catch((e: unknown) => uvException(e, "rmdir", dir));
}

function rmAsync(path: PathLike, options?: Dynamic): Promise<void> {
	const file = toPath(path);
	if (options !== undefined) validateObject(options, "options");
	const { recursive, force } = optionsOf(options, { recursive: false, force: false });
	validateBoolean(recursive, "options.recursive");
	validateBoolean(force, "options.force");
	if (recursive) return removeTree(file, options, force);
	return removeEntry(file, false, force);
}

async function removeTree(file: string, options: Dynamic, force: boolean): Promise<void> {
	const maxRetries = options?.maxRetries ?? 0;
	const retryDelay = options?.retryDelay ?? 100;
	validateUint32(maxRetries, "options.maxRetries");
	validateUint32(retryDelay, "options.retryDelay");
	for (let attempt = 0; ; attempt++) {
		try {
			return await removeEntry(file, true, force);
		} catch (e) {
			if (attempt >= maxRetries || !["EBUSY", "EMFILE", "ENFILE", "ENOTEMPTY", "EPERM"].includes(e.code)) throw e;
			await delay(retryDelay * (attempt + 1));
		}
	}
}

async function removeEntry(file: string, recursive: boolean, force: boolean): Promise<void> {
	let syscall = "lstat";
	try {
		const st = await submit("stat", file, false);
		if ((st.st_mode & S_IFMT) === S_IFDIR) {
			if (!recursive) throw rmDirectoryError(file);
			syscall = "rm";
			await submit("rmtree", file);
		} else {
			syscall = "unlink";
			await submit("unlink", file);
		}
	} catch (e) {
		if (force && e instanceof builtins.FileNotFoundError) return;
		if (e.code === "ERR_FS_EISDIR") throw e;
		uvException(e, syscall, file);
	}
}

function renameAsync(oldPath: PathLike, newPath: PathLike): Promise<void> {
	const from = toPath(oldPath, "oldPath");
	const to = toPath(newPath, "newPath");
	return submit("rename", from, to).catch((e: unknown) => uvException(e, "rename", from, to));
}

function copyFileAsync(src: PathLike, dest: PathLike, mode = 0): Promise<void> {
	const from = toPath(src, "src");
	const to = toPath(dest, "dest");
	validateInt32(mode, "mode", 0, 7);
	return submit("copyFile", from, to, mode).catch((e: unknown) => uvException(e, "copyfile", from, to));
}

function realpathAsync(path: PathLike, options: Dynamic, native: boolean): Promise<string | Buffer> {
	const file = toPath(path);
	const encoding = pathEncoding(options);
	return submit("realpath", native ? file : absolutePath(file)).then(
		(result: string) => encodedPath(result, encoding),
		(e: unknown) => uvException(e, native ? "realpath" : "lstat", file || undefined),
	);
}

function realpathNativeAsync(path: PathLike, options?: Dynamic): Promise<string | Buffer> {
	return realpathAsync(path, options, true);
}

function accessAsync(path: PathLike, mode = F_OK): Promise<void> {
	const file = toPath(path);
	mode ??= F_OK;
	validateInt32(mode, "mode", 0, 7);
	if (embedded?.has(file) || directoryEntries(file)) {
		if ((mode & (directoryEntries(file) ? W_OK : ~R_OK)) !== 0) uvException(builtins.OSError(errno.EACCES, "Permission denied"), "access", file);
		return Promise.resolve();
	}
	return submit("access", file, mode).catch((e: unknown) => uvException(e, "access", file));
}

interface OpenResult {
	open: number;
	openHandle: FileOwner;
}

/** Materialize a raw descriptor for fs.open, or an owning cell for fs.promises.open. */
function openDescriptor<K extends keyof OpenResult>(operation: K, path: PathLike, flags: Dynamic, mode: number | string): Promise<OpenResult[K]> {
	const file = toPath(path);
	return submit(operation, file, flagsOf(flags, "r"), modeOf(mode ?? 0o666) & 0o7777).catch((e: unknown) => uvException(e, "open", file));
}

function openAsync(path: PathLike, flags?: Dynamic, mode: number | string = 0o666): Promise<number> {
	return openDescriptor("open", path, flags, mode);
}

function closeAsync(fd: number): Promise<void> {
	validateFd(fd);
	return submit("close", fd).catch((e: unknown) => uvException(e, "close"));
}

/**
 * The callback form of `op` (its last argument is the callback): `callback(error)`,
 * `callback(null)`, or `callback(null, result)` from a tick after the operation completes,
 * so an error the callback throws is uncaught.
 */
function callbackForm(op: (...args: Dynamic[]) => Promise<Dynamic>): (...args: Dynamic[]) => void {
	return (...args: Dynamic[]): void => {
		const callback = args.pop();
		validateFunction(callback, "cb");
		op(...args).then(
			(result: Dynamic) => (result === undefined ? nextTick(callback, null) : nextTick(callback, null, result)),
			(error: unknown) => nextTick(callback, error),
		);
	};
}

/** The promise form of `op`: like Node's `fs/promises` async functions, an invalid argument rejects. */
function promiseForm(op: (...args: Dynamic[]) => Promise<Dynamic>): (...args: Dynamic[]) => Promise<Dynamic> {
	return (...args: Dynamic[]): Promise<Dynamic> => {
		try {
			return op(...args);
		} catch (e) {
			return Promise.reject(e);
		}
	};
}

export const readFile = callbackForm(readFileAsync);
export const writeFile = callbackForm(writeFileAsync);
export const appendFile = callbackForm(appendFileAsync);
export const readdir = callbackForm(readdirAsync);
export const stat = callbackForm(statAsync);
export const lstat = callbackForm(lstatAsync);
export const fstat = callbackForm(fstatAsync);
export const mkdir = callbackForm(mkdirAsync);
export const mkdtemp = callbackForm(mkdtempAsync);
export const unlink = callbackForm(unlinkAsync);
export const rmdir = callbackForm(rmdirAsync);
export const rm = callbackForm(rmAsync);
export const rename = callbackForm(renameAsync);
export const copyFile = callbackForm(copyFileAsync);
export const realpath = ObjectAssign(callbackForm((path, options) => realpathAsync(path, options, false)), {
	native: callbackForm(realpathNativeAsync),
});
export const access = callbackForm(accessAsync);
export const open = callbackForm(openAsync);
export const close = callbackForm(closeAsync);
export const utimes = callbackForm(utimesAsync);
export const lutimes = callbackForm(lutimesAsync);
export const futimes = callbackForm(futimesAsync);

/** `exists(path, callback)`: `callback(boolean)`, without an error argument; an invalid path is `false` at once. */
export function exists(path: PathLike, callback: (exists: boolean) => void): void {
	validateFunction(callback, "cb");
	let file: string;
	try {
		file = toPath(path);
	} catch {
		callback(false);
		return;
	}
	submit("stat", file, true).then(
		() => nextTick(callback, true),
		() => nextTick(callback, false),
	);
}

export const {ReadStream, WriteStream} = streamClasses({path: toPath, open: openAsync, close: closeAsync});

export function createReadStream(path: PathLike | null | undefined, options?: Dynamic): Dynamic {
	return new ReadStream(path, options);
}
export function createWriteStream(path: PathLike | null | undefined, options?: Dynamic): Dynamic {
	return new WriteStream(path, options);
}

/** The callback API has two success values, unlike Bun's numeric fs.promises.read. */
export function read(fd: number, ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	fdOps.readResult(fd, ...args).then(
		({bytesRead, buffer}) => nextTick(cb, null, bytesRead, buffer),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(read, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm(fdOps.readResult), configurable: true});

/**
 * `write(fd, buffer[, offset[, length[, position]]], cb)`, `write(fd, buffer, options, cb)` or
 * `write(fd, string[, position[, encoding]], cb)`: `cb(error, written, bufferOrString)`.
 */
export function write(fd: number, data: Dynamic, ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateFd(fd);
	fdOps.write(fd, data, ...args).then(
		(written: number) => nextTick(cb, null, written, data),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(write, SymbolFor("nodejs.util.promisify.custom"), {
	value: (fd: number, data: Dynamic, ...args: Dynamic[]): Promise<Dynamic> =>
		promiseForm(fdOps.write)(fd, data, ...args).then((bytesWritten: number) => ({bytesWritten, buffer: data})),
	configurable: true,
});

/** `writev(fd, buffers[, position], cb)`: `cb(error, bytesWritten, buffers)`. */
export function writev(fd: number, buffers: Dynamic[], ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateFd(fd);
	fdOps.writev(fd, buffers, ...args).then(
		({bytesWritten}) => nextTick(cb, null, bytesWritten, buffers),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(writev, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm(fdOps.writev), configurable: true});

/** `readv(fd, buffers[, position], cb)`: `cb(error, bytesRead, buffers)`. */
export function readv(fd: number, buffers: Dynamic[], ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateFd(fd);
	fdOps.readv(fd, buffers, ...args).then(
		({bytesRead}) => nextTick(cb, null, bytesRead, buffers),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(readv, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm(fdOps.readv), configurable: true});

export const fsync = callbackForm(fdOps.fsync);
export const fdatasync = callbackForm(fdOps.fdatasync);
export const ftruncate = callbackForm(fdOps.ftruncate);
export const fchmod = callbackForm(fdOps.fchmod);
export const fchown = callbackForm(fdOps.fchown);

const makeFileHandle = bindFileMethods({
	readFile: readFileAsync, writeFile: writeFileDataAsync, stat: fstatAsync,
	readSync, writeSync, createReadStream, createWriteStream,
});

async function openHandle(path: PathLike, flags?: Dynamic, mode: string | number = 0o666): Promise<FileHandle> {
	return makeFileHandle(await openDescriptor("openHandle", path, flags, mode));
}

function readFilePromise(file: FileHandle | PathLike | number, options?: Dynamic): Promise<Dynamic> {
	return file instanceof FileHandle ? file.readFile(options) : readFileAsync(file, options);
}

function writeFilePromise(file: FileHandle | PathLike | number, data: Dynamic, options?: Dynamic): Promise<void> {
	return file instanceof FileHandle ? file.writeFile(data, options) : writeFileDataAsync(file, data, options);
}

function appendFilePromise(file: FileHandle | PathLike | number, data: Dynamic, options?: Dynamic): Promise<void> {
	return file instanceof FileHandle ? file.appendFile(data, options) : writeFileDataAsync(file, data, options, "a");
}

export { Dir };

function chmodPath(op: "chmod" | "lchmod", path: PathLike, mode: number | string): Promise<void> {
	const file = toPath(path);
	return submit(op, file, modeOf(mode)).catch((e: unknown) => uvException(e, op, file));
}

function chmodAsync(path: PathLike, mode: number | string): Promise<void> {
	return chmodPath("chmod", path, mode);
}

function lchmodAsync(path: PathLike, mode: number | string): Promise<void> {
	if (sys.platform !== "darwin") throw methodNotImplemented("lchmod()");
	return chmodPath("lchmod", path, mode);
}

function chownPath(op: "chown" | "lchown", path: PathLike, uid: number, gid: number): Promise<void> {
	const file = toPath(path);
	return submit(op, file, ownerId(uid, "uid"), ownerId(gid, "gid")).catch((e: unknown) => uvException(e, op, file));
}

function chownAsync(path: PathLike, uid: number, gid: number): Promise<void> {
	return chownPath("chown", path, uid, gid);
}

function lchownAsync(path: PathLike, uid: number, gid: number): Promise<void> {
	return chownPath("lchown", path, uid, gid);
}

function linkAsync(existingPath: PathLike, newPath: PathLike): Promise<void> {
	const source = toPath(existingPath, "oldPath");
	const dest = toPath(newPath, "newPath");
	return submit("link", source, dest).catch((e: unknown) => uvException(e, "link", source, dest));
}

function symlinkAsync(target: PathLike, path: PathLike, type?: string): Promise<void> {
	const source = toPath(target, "target");
	const dest = toPath(path);
	let flags: number;
	if (type === undefined || type === null) flags = -1; // Windows must inspect the target to infer its type.
	else if (type === "file") flags = 0;
	else if (type === "dir") flags = 1;
	else if (type === "junction") flags = 2;
	else {
		const received = typeof type === "string" ? ` Received "${type}"` : "";
		throw codedError("ERR_INVALID_ARG_VALUE", `Symlink type must be one of "dir", "file", or "junction".${received}`, TypeError);
	}
	const linkTarget = sys.platform === "win32" ? source.replace(/\//g, "\\") : source;
	return submit("symlink", linkTarget, dest, flags).catch((e: unknown) => uvException(e, "symlink", source, dest));
}

function readlinkAsync(path: PathLike, options?: Dynamic): Promise<string | Buffer> {
	const file = toPath(path);
	const encoding = pathEncoding(options);
	return submit("readlink", file).then(
		(bytes: Dynamic) => decode(bytes, encoding),
		(e: unknown) => uvException(e, "readlink", file),
	);
}

function truncateAsync(path: PathLike, len = 0): Promise<void> {
	const file = toPath(path);
	return submit("truncate", file, lengthOf(len)).catch((e: unknown) => uvException(e, "truncate", file));
}

function timePath(op: "utimes" | "lutimes", path: PathLike, atime: unknown, mtime: unknown): Promise<void> {
	const file = toPath(path);
	return submit(op, file, timestampOf(atime, "time"), timestampOf(mtime, "time")).catch(
		(e: unknown) => uvException(e, op === "utimes" ? "utime" : "lutime", file),
	);
}

function utimesAsync(path: PathLike, atime: unknown, mtime: unknown): Promise<void> {
	return timePath("utimes", path, atime, mtime);
}

function lutimesAsync(path: PathLike, atime: unknown, mtime: unknown): Promise<void> {
	return timePath("lutimes", path, atime, mtime);
}

function futimesAsync(fd: number, atime: unknown, mtime: unknown): Promise<void> {
	validateFd(fd);
	return fdOps.futimes(fd, atime, mtime);
}

const statFsPrototype = ObjectDefineProperty({}, Symbol.toStringTag, { value: "StatFs", configurable: true });
const bigintStatFsPrototype = ObjectDefineProperty({}, Symbol.toStringTag, { value: "BigIntStatFs", configurable: true });

function statfsAsync(path: PathLike, options?: Dynamic): Promise<Dynamic> {
	const file = toPath(path);
	const bigint = options?.bigint;
	if (bigint !== undefined && typeof bigint !== "boolean") {
		throw codedError("ERR_INVALID_ARG_TYPE", `The "bigint" property must be of type boolean, got ${typeof bigint}`, TypeError);
	}
	return submit("statfs", file, bigint === true).then(
		(result: Dynamic) => Object.setPrototypeOf(result, bigint ? bigintStatFsPrototype : statFsPrototype),
		(e: unknown) => uvException(e, "statfs", file),
	);
}

// ---------------------------------------------------------------------------------------
// Watching: `fs.watch` over the native watcher, and `fs.watchFile` as a polling stat watch.
// ---------------------------------------------------------------------------------------

/** `fs.watch`: an `EventEmitter` of `change`, `error` and `close` over one native watch. */
class FSWatcher extends EventEmitter {
	#watch: PathWatch | undefined;

	/** Starts the native subscription; `fs.watch` validates `filename` and `options` first. */
	constructor(filename: string, options: Dynamic) {
		super();
		this.#watch = openWatch(filename, options, {
			event: (eventType, name) => this.emit("change", eventType, name),
			error: (error) => {
				this.#watch = undefined;
				// `throwIfNoEntry: false` swallows a missing path, as Node's unstarted watcher does.
				if (options.throwIfNoEntry === false && "code" in error && String(error.code) === "ENOENT") return;
				this.emit("error", error);
			},
		});
	}
	/** Stops the watch and emits `close` on a later tick; a second call is a no-op. */
	close(): void {
		const watch = this.#watch;
		if (watch === undefined) return;
		this.#watch = undefined;
		void watch.close();
		nextTick(() => this.emit("close"));
	}
	ref(): this {
		this.#watch?.ref();
		return this;
	}
	unref(): this {
		this.#watch?.unref();
		return this;
	}
}

/**
 * Watches `filename` for changes. The returned `FSWatcher` emits `change` with the event
 * type and the changed name; a missing path throws `ENOENT` at once, like Node's.
 */
export function watch(filename: PathLike, options?: Dynamic, listener?: Dynamic): FSWatcher {
	if (typeof options === "function") {
		listener = options;
		options = undefined;
	}
	const opts = optionsOf(options, { persistent: true, recursive: false, encoding: "utf8" });
	const file = toPath(filename);
	validateBoolean(opts.persistent, "options.persistent");
	validateBoolean(opts.recursive, "options.recursive");
	if (opts.encoding !== undefined && opts.encoding !== "buffer" && !Buffer.isEncoding(opts.encoding)) {
		throw invalidArgValue("encoding", opts.encoding, "is invalid encoding");
	}
	if (opts.signal !== undefined) validateAbortSignal(opts.signal, "options.signal");
	// The native start is asynchronous, so check the path here to throw like Node does.
	if (opts.throwIfNoEntry !== false) {
		try {
			posix.stat(file);
		} catch (e) {
			uvException(e, "watch", file);
		}
	}
	const watcher = new FSWatcher(file, opts);
	if (listener !== undefined) watcher.on("change", listener);
	const signal = opts.signal;
	if (signal !== undefined) {
		if (signal.aborted) nextTick(() => watcher.close());
		else {
			const onabort = () => watcher.close();
			signal.addEventListener("abort", onabort, { once: true });
			watcher.once("close", () => signal.removeEventListener("abort", onabort));
		}
	}
	return watcher;
}

/** `fs.watchFile`'s zero stat: what a poll reports while the file does not exist. */
const ZERO_STAT: Record<string, number> = {
	st_dev: 0, st_mode: 0, st_nlink: 0, st_uid: 0, st_gid: 0, st_rdev: 0, st_blksize: 0,
	st_ino: 0, st_size: 0, st_blocks: 0, st_atime: 0, st_mtime: 0, st_ctime: 0, st_birthtime: 0,
	st_atime_ns: 0, st_mtime_ns: 0, st_ctime_ns: 0, st_birthtime_ns: 0,
};

/** libuv's `statbuf_eq`: the fields whose change makes a poll report a change. */
function sameStat(a: Dynamic, b: Dynamic): boolean {
	return a.st_ctime_ns === b.st_ctime_ns && a.st_mtime_ns === b.st_mtime_ns
		&& (a.st_birthtime_ns ?? 0) === (b.st_birthtime_ns ?? 0)
		&& a.st_size === b.st_size && a.st_mode === b.st_mode
		&& a.st_uid === b.st_uid && a.st_gid === b.st_gid && a.st_ino === b.st_ino;
}

/**
 * `fs.watchFile`: polls `filename` and emits `change` with the current and previous stats,
 * like libuv's `uv_fs_poll` (the first poll is immediate, and a missing file reports zeroed
 * stats). Its timers are unreferenced while `persistent` is false.
 */
class StatWatcher extends EventEmitter {
	#file: string;
	#bigint: boolean;
	#timer: Dynamic;
	#kick: Dynamic;
	#state = 0; // 0 before the first poll, 1 while the file exists, -1 while it is missing
	#previous: Dynamic; // the last successful stat, or undefined when there has never been one

	constructor(bigint: boolean) {
		super();
		this.#bigint = bigint;
	}
	/** Starts the poll loop; a second call is a no-op, as Node's stub `start` is. */
	start(filename: string, persistent: boolean, interval: number): void {
		if (this.#timer !== undefined) return;
		this.#file = filename;
		this.#timer = setInterval(() => this.#poll(), interval);
		this.#kick = setTimeout(() => this.#poll(), 0);
		if (!persistent) this.unref();
	}
	/** Stops polling and emits `stop` on a later tick. */
	stop(): void {
		if (this.#timer === undefined) return;
		clearInterval(this.#timer);
		clearTimeout(this.#kick);
		this.#timer = undefined;
		this.#kick = undefined;
		nextTick(() => this.emit("stop"));
	}
	ref(): this {
		this.#timer?.ref();
		this.#kick?.ref();
		return this;
	}
	unref(): this {
		this.#timer?.unref();
		this.#kick?.unref();
		return this;
	}
	#stats(st: Dynamic): Dynamic {
		return this.#bigint ? new BigIntStats(st) : new Stats(st);
	}
	#emitChange(current: Dynamic, previous: Dynamic): void {
		this.emit("change", this.#stats(current), this.#stats(previous));
	}
	#poll(): void {
		let current: Dynamic;
		try {
			current = posix.stat(this.#file);
		} catch {
			current = undefined;
		}
		if (this.#state === 0) {
			if (current === undefined) {
				this.#state = -1;
				this.#emitChange(ZERO_STAT, ZERO_STAT);
			} else {
				this.#state = 1;
				this.#previous = current;
			}
			return;
		}
		if (current === undefined) {
			if (this.#state !== -1) {
				this.#state = -1;
				this.#emitChange(ZERO_STAT, this.#previous ?? ZERO_STAT);
			}
			return;
		}
		if (this.#state !== 1 || !sameStat(this.#previous, current)) {
			this.#state = 1;
			const previous = this.#previous ?? ZERO_STAT;
			this.#previous = current;
			this.#emitChange(current, previous);
		}
	}
}

/** Live `watchFile` watchers, keyed by absolute path and shared between callers like Node's. */
const statWatchers = new Map<string, StatWatcher>();

/** Watches `filename` by polling; `listener(curr, prev)` runs for each change. */
export function watchFile(filename: PathLike, options?: Dynamic, listener?: Dynamic): StatWatcher {
	const file = resolvePath(toPath(filename));
	if (options === null || typeof options !== "object") {
		listener = options;
		options = undefined;
	}
	validateFunction(listener, "listener");
	const interval = options?.interval ?? 5007;
	validateUint32(interval, "interval");
	let watcher = statWatchers.get(file);
	if (watcher === undefined) {
		watcher = new StatWatcher(options?.bigint ?? false);
		watcher.start(file, options?.persistent ?? true, interval);
		statWatchers.set(file, watcher);
	}
	watcher.on("change", listener);
	return watcher;
}

/** Removes one `watchFile` listener, or every one when `listener` is omitted. */
export function unwatchFile(filename: PathLike, listener?: Dynamic): void {
	const file = resolvePath(toPath(filename));
	const watcher = statWatchers.get(file);
	if (watcher === undefined) return;
	if (typeof listener === "function") watcher.removeListener("change", listener);
	else watcher.removeAllListeners("change");
	if (watcher.listenerCount("change") === 0) {
		watcher.stop();
		statWatchers.delete(file);
	}
}

/** Promise-based filesystem shared by CommonJS, ESM, and the parent module. */
export const promises = {
	...createTraversal({
		fs: () => promises, toPath, readdirSync, pathEncoding, encodedPath,
		dirent: (name: string, mode: number, parent: string) => new Dirent(name, direntType(mode), parent),
	}),
	open: promiseForm(openHandle),
	close: promiseForm(closeAsync),
	read: fdOps.read,
	readv: fdOps.readv,
	write: fdOps.write,
	writev: fdOps.writev,
	fchmod: fdOps.fchmod,
	fchown: fdOps.fchown,
	fdatasync: fdOps.fdatasync,
	fstat: promiseForm(fstatAsync),
	fsync: fdOps.fsync,
	ftruncate: fdOps.ftruncate,
	futimes: fdOps.futimes,
	chmod: promiseForm(chmodAsync),
	chown: promiseForm(chownAsync),
	lchmod: promiseForm(lchmodAsync),
	lchown: promiseForm(lchownAsync),
	link: promiseForm(linkAsync),
	lutimes: promiseForm(lutimesAsync),
	readlink: promiseForm(readlinkAsync),
	statfs: promiseForm(statfsAsync),
	symlink: promiseForm(symlinkAsync),
	truncate: promiseForm(truncateAsync),
	utimes: promiseForm(utimesAsync),
	watch: (path: PathLike, options?: Dynamic) => watchPath(toPath(path), options),
	exists: async (path: PathLike): Promise<boolean> => {
		try {
			await accessAsync(path);
			return true;
		} catch {
			return false;
		}
	},
	readFile: promiseForm(readFilePromise),
	writeFile: promiseForm(writeFilePromise),
	appendFile: promiseForm(appendFilePromise),
	readdir: promiseForm(readdirAsync),
	stat: promiseForm(statAsync),
	lstat: promiseForm(lstatAsync),
	mkdir: promiseForm(mkdirAsync),
	mkdtemp: promiseForm(mkdtempAsync),
	unlink: promiseForm(unlinkAsync),
	rmdir: promiseForm(rmdirAsync),
	rm: promiseForm(rmAsync),
	rename: promiseForm(renameAsync),
	copyFile: promiseForm(copyFileAsync),
	realpath: promiseForm(realpathNativeAsync),
	access: promiseForm(accessAsync),
	constants,
};

export default {
	constants,
	F_OK,
	R_OK,
	W_OK,
	X_OK,
	Dir,
	Dirent,
	Stats,
	ReadStream,
	WriteStream,
	createReadStream,
	createWriteStream,
	read,
	readv,
	write,
	writev,
	fsync,
	fdatasync,
	ftruncate,
	fchmod,
	fchown,
	openSync,
	closeSync,
	readFileSync,
	writeFileSync,
	appendFileSync,
	writeSync,
	readSync,
	existsSync,
	accessSync,
	readdirSync,
	statSync,
	lstatSync,
	fstatSync,
	mkdirSync,
	mkdtempSync,
	unlinkSync,
	rmdirSync,
	rmSync,
	renameSync,
	copyFileSync,
	realpathSync,
	readlinkSync,
	symlinkSync,
	chmodSync,
	truncateSync,
	readFile,
	writeFile,
	appendFile,
	readdir,
	stat,
	lstat,
	fstat,
	mkdir,
	mkdtemp,
	unlink,
	rmdir,
	rm,
	rename,
	copyFile,
	realpath,
	access,
	open,
	close,
	exists,
	utimes,
	futimes,
	lutimes,
	utimesSync,
	futimesSync,
	lutimesSync,
	watch,
	watchFile,
	unwatchFile,
	promises,
};
