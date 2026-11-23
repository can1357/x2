// node:fs — the file system over Python's `posix`: the synchronous API, and the callback
// and promise APIs on top of it.
//
// Errors carry Node's libuv codes and messages (`ENOENT: no such file or directory, open
// 'x'`). Writes to file descriptors 1 and 2 flush Python's `sys.stdout` / `sys.stderr`
// first, so they keep their order with `console.log` and `process.stdout.write`.
//
// The callback and promise functions run the synchronous call in a later turn of the
// event loop (`setImmediate`), so they complete in order and never block other callbacks
// between them; there is no thread pool. Not supported: watchers, streams, `fs.Dir`,
// `FileHandle`.

import * as builtins from "py:builtins";
import * as errno from "py:errno";
import * as os from "py:os";
import * as posix from "py:posix";
import * as sys from "py:sys";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, uvException } from "internal:errors";
import { inspect } from "internal:util/inspect";
import { validateFunction, validateInt32 } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type PathLike = string | Uint8Array | URL;

const S_IFMT = 0o170000;
const S_IFREG = 0o100000;
const S_IFDIR = 0o040000;
const S_IFCHR = 0o020000;
const S_IFBLK = 0o060000;
const S_IFIFO = 0o010000;
const S_IFLNK = 0o120000;
const S_IFSOCK = 0o140000;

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
		text = Buffer.from(path.buffer, path.byteOffset, path.byteLength).toString("utf8");
	} else if (path !== null && typeof path === "object" && typeof path.href === "string") {
		if (path.protocol !== "file:") throw codedError("ERR_INVALID_URL_SCHEME", "The URL must be of scheme file", TypeError);
		text = decodeURIComponent(path.pathname);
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

export function readFileSync(file: PathLike | number, options?: Dynamic): Dynamic {
	const { encoding, flag } = optionsOf(options, { encoding: null, flag: "r" });
	if (encoding !== null && encoding !== "buffer" && !Buffer.isEncoding(encoding)) {
		throw codedError("ERR_INVALID_ARG_VALUE", `The argument 'encoding' is invalid encoding. Received ${inspect(encoding)}`, TypeError);
	}
	const fd = isFd(file) ? (file as number) : openFd(toPath(file), flagsOf(flag, "r"), 0o666);
	try {
		return decode(readAll(fd), encoding);
	} catch (e) {
		return uvException(e, "read");
	} finally {
		if (!isFd(file)) posix.close(fd);
	}
}

export function writeFileSync(file: PathLike | number, data: Dynamic, options?: Dynamic): void {
	const { encoding, flag, mode } = optionsOf(options, { encoding: "utf8", flag: "w", mode: 0o666 });
	const bytes = bytesOf(data, encoding);
	const fd = isFd(file) ? (file as number) : openFd(toPath(file), flagsOf(flag, "w"), mode);
	try {
		writeAll(fd, bytes);
	} catch (e) {
		uvException(e, "write");
	} finally {
		if (!isFd(file)) posix.close(fd);
	}
}

export function appendFileSync(file: PathLike | number, data: Dynamic, options?: Dynamic): void {
	const resolved = optionsOf(options, { encoding: "utf8", flag: "a", mode: 0o666 });
	writeFileSync(file, data, resolved);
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
		posix.stat(toPath(path));
		return true;
	} catch {
		return false;
	}
}

export function accessSync(path: PathLike, mode = F_OK): void {
	const file = toPath(path);
	if (posix.access(file, mode)) return;
	try {
		posix.stat(file);
	} catch (e) {
		uvException(e, "access", file);
	}
	uvException(builtins.OSError(errno.EACCES, "Permission denied"), "access", file);
}

const kType = Symbol("type");

/** libuv's directory entry types. */
const UV_DIRENT_UNKNOWN = 0;
const UV_DIRENT_FILE = 1;
const UV_DIRENT_DIR = 2;
const UV_DIRENT_LINK = 3;
const UV_DIRENT_FIFO = 4;
const UV_DIRENT_SOCKET = 5;
const UV_DIRENT_CHAR = 6;
const UV_DIRENT_BLOCK = 7;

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

export class Dirent {
	name: Dynamic;
	parentPath: string;
	constructor(name: Dynamic, type: number, parentPath: string) {
		this.name = name;
		this.parentPath = parentPath;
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

/** The entry names of `dir` in byte order (libuv's `scandir` order). */
function listDirectory(dir: string): string[] {
	try {
		return builtins.sorted(posix.listdir(dir));
	} catch (e) {
		return uvException(e, "scandir", dir);
	}
}

export function readdirSync(path: PathLike, options?: Dynamic): Dynamic[] {
	const { encoding, withFileTypes, recursive } = optionsOf(options, { encoding: "utf8", withFileTypes: false, recursive: false });
	const root = toPath(path);
	const result: Dynamic[] = [];
	const pending = [""];
	while (pending.length > 0) {
		const relative = pending.shift() as string;
		const dir = relative === "" ? root : os.path.join(root, relative);
		for (const name of listDirectory(dir)) {
			const entry = relative === "" ? name : os.path.join(relative, name);
			let type = UV_DIRENT_UNKNOWN;
			if (withFileTypes || recursive) {
				try {
					type = direntType(posix.lstat(os.path.join(dir, name)).st_mode);
				} catch {
					type = UV_DIRENT_UNKNOWN;
				}
			}
			if (recursive && type === UV_DIRENT_DIR) pending.push(entry);
			const shown = encoding === "buffer" ? Buffer.from(withFileTypes ? name : entry) : withFileTypes ? name : entry;
			result.push(withFileTypes ? new Dirent(shown, type, dir) : shown);
		}
	}
	return result;
}

export class Stats {
	dev: number;
	mode: number;
	nlink: number;
	uid: number;
	gid: number;
	rdev: number;
	blksize: number;
	ino: number;
	size: number;
	blocks: number;
	atimeMs: number;
	mtimeMs: number;
	ctimeMs: number;
	birthtimeMs: number;

	constructor(st: Dynamic) {
		this.dev = st.st_dev;
		this.mode = st.st_mode;
		this.nlink = st.st_nlink;
		this.uid = st.st_uid;
		this.gid = st.st_gid;
		this.rdev = st.st_rdev;
		this.blksize = st.st_blksize;
		this.ino = st.st_ino;
		this.size = st.st_size;
		this.blocks = st.st_blocks;
		this.atimeMs = st.st_atime_ns / 1e6;
		this.mtimeMs = st.st_mtime_ns / 1e6;
		this.ctimeMs = st.st_ctime_ns / 1e6;
		const birth = builtins.getattr(st, "st_birthtime", null);
		this.birthtimeMs = birth === null ? this.ctimeMs : birth * 1000;
	}

	get atime(): Date {
		return new Date(this.atimeMs);
	}
	get mtime(): Date {
		return new Date(this.mtimeMs);
	}
	get ctime(): Date {
		return new Date(this.ctimeMs);
	}
	get birthtime(): Date {
		return new Date(this.birthtimeMs);
	}
	isFile(): boolean {
		return (this.mode & S_IFMT) === S_IFREG;
	}
	isDirectory(): boolean {
		return (this.mode & S_IFMT) === S_IFDIR;
	}
	isSymbolicLink(): boolean {
		return (this.mode & S_IFMT) === S_IFLNK;
	}
	isFIFO(): boolean {
		return (this.mode & S_IFMT) === S_IFIFO;
	}
	isSocket(): boolean {
		return (this.mode & S_IFMT) === S_IFSOCK;
	}
	isCharacterDevice(): boolean {
		return (this.mode & S_IFMT) === S_IFCHR;
	}
	isBlockDevice(): boolean {
		return (this.mode & S_IFMT) === S_IFBLK;
	}
}

/** `stat`/`lstat` of `path`; with `throwIfNoEntry: false` a missing entry is `undefined`. */
function statWith(syscall: "stat" | "lstat", path: PathLike, options?: Dynamic): Stats | undefined {
	const file = toPath(path);
	try {
		return new Stats(syscall === "stat" ? posix.stat(file) : posix.lstat(file));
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
		return new Stats(posix.fstat(fd));
	} catch (e) {
		return uvException(e, "fstat");
	}
}

/** `mkdir`; with `recursive` it creates missing parents and returns the first directory it created. */
export function mkdirSync(path: PathLike, options?: Dynamic): string | undefined {
	const { recursive, mode } = typeof options === "number" || typeof options === "string"
		? { recursive: false, mode: options }
		: optionsOf(options, { recursive: false, mode: 0o777 });
	const dir = toPath(path);
	const permissions = typeof mode === "string" ? Number.parseInt(mode, 8) : mode;
	if (!recursive) {
		try {
			posix.mkdir(dir, permissions);
		} catch (e) {
			uvException(e, "mkdir", dir);
		}
		return undefined;
	}
	const target = os.path.abspath(dir);
	const missing: string[] = [];
	for (let current = target; !os.path.lexists(current); current = os.path.dirname(current)) missing.push(current);
	if (missing.length === 0) {
		if (os.path.isdir(target)) return undefined;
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
	if (!recursive) {
		const err: Dynamic = new Error(`Path is a directory: rm returned EISDIR (is a directory) ${file}`);
		err.name = "SystemError";
		err.code = "ERR_FS_EISDIR";
		err.errno = errno.EISDIR;
		err.syscall = "rm";
		err.path = file;
		throw err;
	}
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
	if (mode & constants.COPYFILE_EXCL && os.path.lexists(to)) {
		uvException(builtins.OSError(errno.EEXIST, "File exists"), "copyfile", from, to);
	}
	try {
		builtins.__import__("shutil").copyfile(from, to);
	} catch (e) {
		uvException(e, "copyfile", from, to);
	}
}

export function realpathSync(path: PathLike): string {
	const file = toPath(path);
	const absolute = os.path.abspath(file);
	try {
		posix.stat(absolute);
	} catch (e) {
		uvException(e, "lstat", absolute);
	}
	return os.path.realpath(absolute);
}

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

/** The callback form of `sync`: the result arrives as `callback(null, result)` or `callback(error)`. */
function callbackForm(sync: (...args: Dynamic[]) => Dynamic): (...args: Dynamic[]) => void {
	return (...args: Dynamic[]): void => {
		const callback = args.pop();
		validateFunction(callback, "cb");
		setImmediate(() => {
			let result: Dynamic;
			try {
				result = sync(...args);
			} catch (e) {
				callback(e);
				return;
			}
			callback(null, result);
		});
	};
}

/** The promise form of `sync`. */
function promiseForm(sync: (...args: Dynamic[]) => Dynamic): (...args: Dynamic[]) => Promise<Dynamic> {
	return (...args: Dynamic[]): Promise<Dynamic> => {
		const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
		setImmediate(() => {
			try {
				resolve(sync(...args));
			} catch (e) {
				reject(e);
			}
		});
		return promise;
	};
}

export const readFile = callbackForm(readFileSync);
export const writeFile = callbackForm(writeFileSync);
export const appendFile = callbackForm(appendFileSync);
export const readdir = callbackForm(readdirSync);
export const stat = callbackForm(statSync);
export const lstat = callbackForm(lstatSync);
export const fstat = callbackForm(fstatSync);
export const mkdir = callbackForm(mkdirSync);
export const unlink = callbackForm(unlinkSync);
export const rmdir = callbackForm(rmdirSync);
export const rm = callbackForm(rmSync);
export const rename = callbackForm(renameSync);
export const copyFile = callbackForm(copyFileSync);
export const realpath = callbackForm(realpathSync);
export const access = callbackForm(accessSync);
export const open = callbackForm(openSync);
export const close = callbackForm(closeSync);

/** `exists(path, callback)`: `callback(boolean)`, without an error argument. */
export function exists(path: PathLike, callback: (exists: boolean) => void): void {
	validateFunction(callback, "cb");
	setImmediate(() => callback(existsSync(path)));
}

export const promises = {
	readFile: promiseForm(readFileSync),
	writeFile: promiseForm(writeFileSync),
	appendFile: promiseForm(appendFileSync),
	readdir: promiseForm(readdirSync),
	stat: promiseForm(statSync),
	lstat: promiseForm(lstatSync),
	mkdir: promiseForm(mkdirSync),
	unlink: promiseForm(unlinkSync),
	rmdir: promiseForm(rmdirSync),
	rm: promiseForm(rmSync),
	rename: promiseForm(renameSync),
	copyFile: promiseForm(copyFileSync),
	realpath: promiseForm(realpathSync),
	access: promiseForm(accessSync),
	constants,
};

export default {
	constants,
	F_OK,
	R_OK,
	W_OK,
	X_OK,
	Dirent,
	Stats,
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
	promises,
};
