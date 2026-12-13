// node:fs — the file system. The path and descriptor functions in their synchronous, callback
// and promise forms, `Stats`, `Dirent`, `StatFs` and `FileHandle` are natives
// (`internal:node/fs`, ADR 0200); this module adds streams, watchers, `Dir`, the descriptor
// functions Bun's `fs.promises` adds, and what a standalone executable's embedded files need.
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
import { invalidArgValue, methodNotImplemented, uvException } from "internal:errors";
import { readdirSync as readTypedDirectory, submit } from "internal:fs";
import type { PathWatch } from "internal:fs/watch";
import * as natives from "internal:node/fs";
import { nextTick } from "internal:loop";
import { ObjectAssign, ObjectDefineProperty, ObjectSetPrototypeOf, SymbolFor } from "internal:primordials";
import { defineLazyExports, importLibrary } from "internal:py";
import { lazyModule } from "internal:pyutil";
import { validateAbortSignal, validateBoolean, validateFunction, validateInt32, validateUint32 } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type PathLike = string | Uint8Array | URL;

// Python's `os` loads only if an embedded directory tree needs path joining.
const os: () => Dynamic = lazyModule("os");

// The argument helpers and Bun's descriptor promises load on first use: node:fs's own load
// evaluates neither.
const fsArgs = (): Dynamic => importLibrary("internal:fs/args");
const fdOps = (): Dynamic => importLibrary("internal:fs/fd");
/** `internal:fs/args`' `toPath`: the file name a path argument names. */
const toPath = (path: Dynamic, label?: string): string => fsArgs().toPath(path, label);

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

/**
 * The synchronous path and descriptor functions are natives (`internal:node/fs`). A standalone
 * executable's embedded files also answer `accessSync`, `readdirSync`, `readFileSync` and the
 * `stat` functions.
 */
export const {
	openSync, closeSync, mkdirSync, mkdtempSync, readlinkSync, renameSync, copyFileSync, linkSync, symlinkSync,
	unlinkSync, rmdirSync, rmSync, chmodSync, chownSync, lchownSync, truncateSync, utimesSync, lutimesSync, futimesSync,
	readSync, writeSync, writeFileSync, appendFileSync, statfsSync,
} = natives;

/** `fs.realpathSync`, with the operating system's `realpath` as `.native`. */
export const realpathSync = ObjectAssign(natives.realpathSync, { native: natives.realpathSyncNative });

/** The path of a standalone executable's embedded file or directory `file` names, if any. */
function embeddedFile(file: Dynamic): string | undefined {
	if (typeof file === "number" || natives.isFileHandle(file)) return undefined;
	const path = toPath(file);
	return embedded?.has(path) || directoryEntries(path) ? path : undefined;
}

/** An embedded file's contents as `readFile` returns them; `EISDIR` for an embedded directory. */
function readEmbedded(path: string, options: Dynamic): string | Buffer {
	if (directoryEntries(path)) uvException(builtins.OSError(errno.EISDIR, "Is a directory"), "read", path);
	const { encoding } = fsArgs().optionsOf(options, {});
	const bytes = embedded.get(path).readSync(0, embedded.get(path).size);
	const buffer = Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);
	return encoding == null || encoding === "buffer" ? buffer : buffer.toString(encoding);
}

export const readFileSync: (file: PathLike | number, options?: Dynamic) => Dynamic = !embedded ? natives.readFileSync : (file, options) => {
	const path = embeddedFile(file);
	return path === undefined ? natives.readFileSync(file, options) : readEmbedded(path, options);
};

/**
 * Whether `path` exists: `access(F_OK)`, as Node asks; an invalid path does not exist. A
 * standalone executable's embedded files and directories exist as well.
 */
export const existsSync: (path: PathLike) => boolean = !embedded ? natives.existsSync : (path: PathLike): boolean => {
	let file: string;
	try {
		file = toPath(path);
	} catch {
		return false;
	}
	return embedded.has(file) || directoryEntries(file) !== undefined || natives.existsSync(file);
};

export const accessSync: (path: PathLike, mode?: number) => void = !embedded ? natives.accessSync : (path: PathLike, mode = F_OK): void => {
	const file = toPath(path);
	if (embedded.has(file) || directoryEntries(file)) {
		if ((mode & (directoryEntries(file) ? W_OK : ~R_OK)) === 0) return;
		uvException(builtins.OSError(errno.EACCES, "Permission denied"), "access", file);
	}
	natives.accessSync(file, mode);
};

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

/** Directory entries (`readdir` with `withFileTypes`), metadata (`stat`) and its predicates. */
export const { Dirent, Stats } = natives;
const { statsOf } = natives;

/** A single directory in libuv order, an embedded one included; names alone never require type information. */
function listDirectory(dir: string, typed: boolean): Dynamic[] {
	const entries = directoryEntries(dir);
	if (entries) return typed ? entries : entries.map(([name]) => name);
	try {
		return typed ? readTypedDirectory(dir) : builtins.sorted(posix.listdir(dir));
	} catch (e) {
		return uvException(e, "scandir", dir);
	}
}

/** `readdirSync` in a standalone executable, whose embedded directories only this knows. */
function embeddedReaddirSync(path: PathLike, options?: Dynamic): Dynamic[] {
	const { encoding, withFileTypes, recursive } = fsArgs().optionsOf(options, { encoding: "utf8", withFileTypes: false, recursive: false });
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

export const readdirSync: (path: PathLike, options?: Dynamic) => Dynamic[] = !embedded ? natives.readdirSync : embeddedReaddirSync;

function embeddedStat(asset?: EmbeddedStore) {
	return { st_dev: 0, st_ino: 0, st_mode: asset ? S_IFREG | 0o644 : S_IFDIR | 0o755, st_nlink: 0, st_uid: 0, st_gid: 0, st_rdev: 0,
		st_size: asset?.size ?? 0, st_blksize: 0, st_blocks: 0, st_atime_ns: 0, st_mtime_ns: 0, st_ctime_ns: 0 };
}

/**
 * `stat`/`lstat` of `path` in a standalone executable, whose embedded files and directories
 * have fixed metadata; with `throwIfNoEntry: false` a missing entry is `undefined`.
 */
function embeddedStatWith(native: (path: PathLike, options?: Dynamic) => Dynamic, path: PathLike, options?: Dynamic): Dynamic {
	const file = toPath(path);
	const asset = embedded?.get(file);
	if (asset || directoryEntries(file)) return statsOf(embeddedStat(asset), options?.bigint === true);
	return native(file, options);
}

export const statSync: (path: PathLike, options?: Dynamic) => Dynamic = !embedded
	? natives.statSync
	: (path: PathLike, options?: Dynamic) => embeddedStatWith(natives.statSync, path, options);

export const lstatSync: (path: PathLike, options?: Dynamic) => Dynamic = !embedded
	? natives.lstatSync
	: (path: PathLike, options?: Dynamic) => embeddedStatWith(natives.lstatSync, path, options);

export const { fstatSync } = natives;

// A standalone executable's embedded files also answer `stat`, `lstat`, `access`, `readFile`
// and `readdir`; there these TS functions run before the natives.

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
		return Promise.resolve(statsOf(st, bigint));
	}
	return submit("stat", file, follow).then(
		(st: Dynamic) => statsOf(st, bigint),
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

/**
 * A `ReadStream`'s open and first read of `length` bytes at `position` (-1: the current
 * position) in one job: the descriptor, and the bytes or the read's `OSError`.
 */
function openReadAsync(path: string, flags: Dynamic, mode: number | string, length: number, position: number): Promise<[number, Dynamic]> {
	return submit("openRead", path, fsArgs().flagsOf(flags, "r"), (importLibrary("internal:fs/metadata") as Dynamic).modeOf(mode ?? 0o666) & 0o7777, length, position)
		.catch((e: unknown) => uvException(e, "open", path));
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

/**
 * The callback functions whose operation is one native job are natives (`internal:node/fs`),
 * as are their promise forms below. In a standalone executable `stat`, `lstat` and `access`
 * also answer for the embedded files.
 */
export const {
	fstat, mkdir, mkdtemp, unlink, rename, copyFile, open, close, utimes, lutimes, chmod, chown, lchown, link, symlink,
	readlink, truncate, writeFile, appendFile, rmdir, rm, futimes, statfs,
} = natives;
export const realpath = ObjectAssign(natives.realpath, { native: natives.realpathNative });
export const stat = embedded ? callbackForm(statAsync) : natives.stat;
export const lstat = embedded ? callbackForm(lstatAsync) : natives.lstat;
export const access = embedded ? callbackForm(accessAsync) : natives.access;
const statPromise = embedded ? promiseForm(statAsync) : natives.statPromise;
const lstatPromise = embedded ? promiseForm(lstatAsync) : natives.lstatPromise;
const accessPromise = embedded ? promiseForm(accessAsync) : natives.accessPromise;

export const readFile: (...args: Dynamic[]) => void = !embedded ? natives.readFile : (file: Dynamic, ...args: Dynamic[]): void => {
	const path = embeddedFile(file);
	if (path === undefined) return natives.readFile(file, ...args);
	const callback = args.pop();
	validateFunction(callback, "cb");
	let data: Dynamic;
	try {
		data = readEmbedded(path, args[0]);
	} catch (error) {
		nextTick(callback, error);
		return;
	}
	nextTick(callback, null, data);
};
const readFilePromise = !embedded ? natives.readFilePromise : async (file: Dynamic, options?: Dynamic): Promise<Dynamic> => {
	const path = embeddedFile(file);
	return path === undefined ? natives.readFilePromise(file, options) : readEmbedded(path, options);
};

export const readdir: (...args: Dynamic[]) => void = !embedded ? natives.readdir : callbackForm(async (path: PathLike, options?: Dynamic) => embeddedReaddirSync(path, options));
const readdirPromise = !embedded ? natives.readdirPromise : promiseForm(async (path: PathLike, options?: Dynamic) => embeddedReaddirSync(path, options));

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

// `ReadStream` and `WriteStream` (and their legacy names `FileReadStream`/`FileWriteStream`)
// load `node:stream` on first use, as Node's `lazyLoadStreams` does: they are accessors of
// the CommonJS object (`get ReadStream`/`set ReadStream`, enumerable and configurable) and
// accessor-backed exports of the namespace, so `import { ReadStream }` reads through them.
let readStream: Dynamic;
let writeStream: Dynamic;
let fileReadStream: Dynamic;
let fileWriteStream: Dynamic;

function lazyLoadStreams(): void {
	if (!readStream) {
		({ ReadStream: readStream, WriteStream: writeStream } = (importLibrary("internal:fs/file-stream") as Dynamic).streamClasses({
			path: toPath, open: natives.openPromise, openRead: openReadAsync, close: natives.closePromise,
		}));
		fileReadStream = readStream;
		fileWriteStream = writeStream;
	}
}

export function createReadStream(path: PathLike | null | undefined, options?: Dynamic): Dynamic {
	lazyLoadStreams();
	return new readStream(path, options);
}
export function createWriteStream(path: PathLike | null | undefined, options?: Dynamic): Dynamic {
	lazyLoadStreams();
	return new writeStream(path, options);
}

/** The callback API has two success values, unlike Bun's numeric fs.promises.read. */
export function read(fd: number, ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	fdOps().readResult(fd, ...args).then(
		({bytesRead, buffer}) => nextTick(cb, null, bytesRead, buffer),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(read, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm((...rest: Dynamic[]) => fdOps().readResult(...rest)), configurable: true});

/**
 * `write(fd, buffer[, offset[, length[, position]]], cb)`, `write(fd, buffer, options, cb)` or
 * `write(fd, string[, position[, encoding]], cb)`: `cb(error, written, bufferOrString)`.
 */
export function write(fd: number, data: Dynamic, ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateInt32(fd, "fd", 0);
	fdOps().write(fd, data, ...args).then(
		(written: number) => nextTick(cb, null, written, data),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(write, SymbolFor("nodejs.util.promisify.custom"), {
	value: (fd: number, data: Dynamic, ...args: Dynamic[]): Promise<Dynamic> =>
		promiseForm((...rest: Dynamic[]) => fdOps().write(...rest))(fd, data, ...args).then((bytesWritten: number) => ({bytesWritten, buffer: data})),
	configurable: true,
});

/** `writev(fd, buffers[, position], cb)`: `cb(error, bytesWritten, buffers)`. */
export function writev(fd: number, buffers: Dynamic[], ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateInt32(fd, "fd", 0);
	fdOps().writev(fd, buffers, ...args).then(
		({bytesWritten}) => nextTick(cb, null, bytesWritten, buffers),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(writev, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm((...rest: Dynamic[]) => fdOps().writev(...rest)), configurable: true});

/** `readv(fd, buffers[, position], cb)`: `cb(error, bytesRead, buffers)`. */
export function readv(fd: number, buffers: Dynamic[], ...args: Dynamic[]): void {
	const cb = args.pop();
	validateFunction(cb, "cb");
	validateInt32(fd, "fd", 0);
	fdOps().readv(fd, buffers, ...args).then(
		({bytesRead}) => nextTick(cb, null, bytesRead, buffers),
		(error: unknown) => nextTick(cb, error),
	);
}
ObjectDefineProperty(readv, SymbolFor("nodejs.util.promisify.custom"), {value: promiseForm((...rest: Dynamic[]) => fdOps().readv(...rest)), configurable: true});

export const fsync = callbackForm((...rest: Dynamic[]) => fdOps().fsync(...rest));
export const fdatasync = callbackForm((...rest: Dynamic[]) => fdOps().fdatasync(...rest));
export const ftruncate = callbackForm((...rest: Dynamic[]) => fdOps().ftruncate(...rest));
export const fchmod = callbackForm((...rest: Dynamic[]) => fdOps().fchmod(...rest));
export const fchown = callbackForm((...rest: Dynamic[]) => fdOps().fchown(...rest));


function chmodPath(op: "chmod" | "lchmod", path: PathLike, mode: number | string): Promise<void> {
	const file = toPath(path);
	return submit(op, file, (importLibrary("internal:fs/metadata") as Dynamic).modeOf(mode)).catch((e: unknown) => uvException(e, op, file));
}

function lchmodAsync(path: PathLike, mode: number | string): Promise<void> {
	if (sys.platform !== "darwin") throw methodNotImplemented("lchmod()");
	return chmodPath("lchmod", path, mode);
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
		this.#watch = (importLibrary("internal:fs/watch") as Dynamic).openWatch(filename, options, {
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
	const opts = fsArgs().optionsOf(options, { persistent: true, recursive: false, encoding: "utf8" });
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
		return statsOf(st, this.#bigint);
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
let statWatchers: Map<string, StatWatcher> | undefined;

/** Watches `filename` by polling; `listener(curr, prev)` runs for each change. */
export function watchFile(filename: PathLike, options?: Dynamic, listener?: Dynamic): StatWatcher {
	const file = (importLibrary("node:path") as Dynamic).resolve(toPath(filename));
	if (options === null || typeof options !== "object") {
		listener = options;
		options = undefined;
	}
	validateFunction(listener, "listener");
	const interval = options?.interval ?? 5007;
	validateUint32(interval, "interval");
	statWatchers ??= new Map();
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
	const file = (importLibrary("node:path") as Dynamic).resolve(toPath(filename));
	const watcher = statWatchers?.get(file);
	if (watcher === undefined) return;
	if (typeof listener === "function") watcher.removeListener("change", listener);
	else watcher.removeAllListeners("change");
	if (watcher.listenerCount("change") === 0) {
		watcher.stop();
		statWatchers?.delete(file);
	}
}

/** Promise-based filesystem shared by CommonJS, ESM, and the parent module. */
/** `Dir`, `opendir` and `glob` live in `internal:fs/traversal`, loaded on first use. */
const traversal = (): Dynamic => importLibrary("internal:fs/traversal");

let promisesApi: Dynamic;

/** `fs.promises`, made on first use as Node's `promises` getter makes it. */
function loadPromises(): Dynamic {
	return promisesApi ??= makePromises();
}

const makePromises = (): Dynamic => ({
	...traversal().createTraversal({
		fs: loadPromises, toPath, readdirSync, pathEncoding: fsArgs().pathEncoding, encodedPath: fsArgs().encodedPath,
		dirent: (name: string, mode: number, parent: string) => new Dirent(name, direntType(mode), parent),
	}),
	open: natives.openFileHandlePromise,
	close: natives.closePromise,
	read: fdOps().read,
	readv: fdOps().readv,
	write: fdOps().write,
	writev: fdOps().writev,
	fchmod: fdOps().fchmod,
	fchown: fdOps().fchown,
	fdatasync: fdOps().fdatasync,
	fstat: natives.fstatPromise,
	fsync: fdOps().fsync,
	ftruncate: fdOps().ftruncate,
	futimes: fdOps().futimes,
	chmod: natives.chmodPromise,
	chown: natives.chownPromise,
	lchmod: promiseForm(lchmodAsync),
	lchown: natives.lchownPromise,
	link: natives.linkPromise,
	lutimes: natives.lutimesPromise,
	readlink: natives.readlinkPromise,
	statfs: natives.statfsPromise,
	symlink: natives.symlinkPromise,
	truncate: natives.truncatePromise,
	utimes: natives.utimesPromise,
	watch: (path: PathLike, options?: Dynamic) => (importLibrary("internal:fs/watch") as Dynamic).watchPath(toPath(path), options),
	exists: async (path: PathLike): Promise<boolean> => {
		try {
			await accessPromise(path);
			return true;
		} catch {
			return false;
		}
	},
	readFile: readFilePromise,
	writeFile: natives.writeFilePromise,
	appendFile: natives.appendFilePromise,
	readdir: readdirPromise,
	stat: statPromise,
	lstat: lstatPromise,
	mkdir: natives.mkdirPromise,
	mkdtemp: natives.mkdtempPromise,
	unlink: natives.unlinkPromise,
	rmdir: natives.rmdirPromise,
	rm: natives.rmPromise,
	rename: natives.renamePromise,
	copyFile: natives.copyFilePromise,
	realpath: natives.realpathNativePromise,
	access: accessPromise,
	constants,
});

const fs = {
	constants,
	F_OK,
	R_OK,
	W_OK,
	X_OK,
	Dirent,
	Stats,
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
	linkSync,
	chownSync,
	lchownSync,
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
	chmod,
	chown,
	lchown,
	link,
	symlink,
	readlink,
	truncate,
	utimes,
	futimes,
	lutimes,
	statfs,
	statfsSync,
	utimesSync,
	futimesSync,
	lutimesSync,
	watch,
	watchFile,
	unwatchFile,
	get ReadStream() { lazyLoadStreams(); return readStream; },
	set ReadStream(value: Dynamic) { readStream = value; },
	get WriteStream() { lazyLoadStreams(); return writeStream; },
	set WriteStream(value: Dynamic) { writeStream = value; },
	get FileReadStream() { lazyLoadStreams(); return fileReadStream; },
	set FileReadStream(value: Dynamic) { fileReadStream = value; },
	get FileWriteStream() { lazyLoadStreams(); return fileWriteStream; },
	set FileWriteStream(value: Dynamic) { fileWriteStream = value; },
	// One of Node's `defineLazyProperties`: a data property once read or assigned.
	get Dir() { const value = traversal().Dir; defineDir(value); return value; },
	set Dir(value: Dynamic) { defineDir(value); },
};
const defineDir = (value: Dynamic) => ObjectDefineProperty(fs, "Dir", { writable: true, value });
// `promises` is a getter, as Node's.
ObjectDefineProperty(fs, "promises", { get() { return loadPromises(); }, enumerable: true, configurable: true });
defineLazyExports(import.meta, fs, ["ReadStream", "WriteStream", "FileReadStream", "FileWriteStream", "promises", "Dir"]);

export default fs;
