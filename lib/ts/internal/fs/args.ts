// internal:fs/args — node:fs's argument conversions and the errors and results built in TS:
// Node's path argument (`getValidatedPath`), options, open flags and encodings. The natives of
// internal:node/fs call these for the arguments they do not convert themselves; the TS
// functions of node:fs share them.

import * as builtins from "py:builtins";
import * as posix from "py:posix";
import * as errno from "py:errno";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, invalidArgValue, outOfRange } from "internal:errors";
import { kValidateObjectAllowNullable, validateInt32, validateInteger, validateObject } from "internal:validators";
import { importLibrary } from "internal:py";
import { lazyModule } from "internal:pyutil";
import { inspect } from "internal:util/inspect";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const os: () => Dynamic = lazyModule("os");

/** The file name a path argument names (`name` is the argument's name in errors). */
export function toPath(path: Dynamic, name = "path"): string {
	let text: string;
	if (typeof path === "string") {
		text = path;
	} else if (path instanceof Uint8Array) {
		text = os().fsdecode(builtins.bytes(path));
	} else if (path !== null && typeof path === "object" && typeof path.href === "string") {
		text = (importLibrary("node:url") as Dynamic).fileURLToPath(path);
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
export function optionsOf(options: Dynamic, defaults: Dynamic): Dynamic {
	if (options === undefined || options === null || typeof options === "function") return defaults;
	if (typeof options === "string") return { ...defaults, encoding: options };
	if (typeof options !== "object") throw invalidArgType("options", ["string", "Object"], options);
	return { ...defaults, ...options };
}

/** Node's `stringToFlags`: `open(2)` flags of a flag string (`"r"`, `"w+"`, `"ax"`, …) or number. */
export function flagsOf(flags: Dynamic, fallback: string): number {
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

/** The encoding of a path result (`options` is an encoding or `{ encoding }`), validated. */
export function pathEncoding(options: Dynamic): string {
	const encoding = (typeof options === "string" ? options : options?.encoding) ?? "utf8";
	if (encoding !== "buffer" && !Buffer.isEncoding(encoding)) {
		throw codedError("ERR_INVALID_ARG_VALUE", `encoding '${encoding}' is an invalid encoding`, TypeError);
	}
	return encoding;
}

/** A path result in `encoding`: the string itself for UTF-8, else its file system bytes. */
export function encodedPath(path: string, encoding: string): string | Buffer {
	if (encoding === "utf8" || encoding === "utf-8") return path;
	const bytes = new Buffer(os().fsencode(path));
	return encoding === "buffer" ? bytes : bytes.toString(encoding);
}

/** Python `bytes` as a string in `encoding`, or as a Buffer (`null` / `"buffer"`). */
export function decode(bytes: Dynamic, encoding: Dynamic): Dynamic {
	if (encoding === undefined || encoding === null || encoding === "buffer") return new Buffer(bytes);
	if (encoding === "utf8" || encoding === "utf-8") return bytes.decode("utf-8", "replace");
	return new Buffer(bytes).toString(encoding);
}

/** `rm`'s ERR_FS_EISDIR for a directory without `recursive`. */
export function rmDirectoryError(file: string): Error {
	const err: Dynamic = new Error(`Path is a directory: rm returned EISDIR (is a directory) ${file}`);
	err.name = "SystemError";
	err.code = "ERR_FS_EISDIR";
	err.errno = errno.EISDIR;
	err.syscall = "rm";
	err.path = file;
	return err;
}

/** The `ERR_INVALID_ARG_VALUE` for a `symlink` type other than `dir`, `file` or `junction`. */
export function symlinkTypeError(type: unknown): Error {
	const received = typeof type === "string" ? ` Received "${type}"` : "";
	return codedError("ERR_INVALID_ARG_VALUE", `Symlink type must be one of "dir", "file", or "junction".${received}`, TypeError);
}

/** Node's `assertEncoding`: a truthy encoding must be one `Buffer.isEncoding` knows. */
export function assertEncoding(encoding: Dynamic): void {
	if (encoding && !Buffer.isEncoding(encoding)) throw invalidArgValue("encoding", encoding, "is invalid encoding");
}

function validateBuffer(buffer: Dynamic, name = "buffer"): void {
	if (!ArrayBuffer.isView(buffer)) throw invalidArgType(name, ["Buffer", "TypedArray", "DataView"], buffer);
}

function validatePosition(position: Dynamic, name: string, length: number): void {
	if (typeof position === "number") {
		validateInteger(position, name, -1);
	} else if (typeof position === "bigint") {
		const max = 2n ** 63n - 1n - BigInt(length);
		if (!(position >= -1n && position <= max)) throw outOfRange(name, `>= -1 && <= ${max}`, position);
	} else {
		throw invalidArgType(name, ["integer", "bigint"], position);
	}
}

function validateOffsetLengthRead(offset: number, length: number, bufferLength: number): void {
	if (offset < 0) throw outOfRange("offset", ">= 0", offset);
	if (length < 0) throw outOfRange("length", ">= 0", length);
	if (offset + length > bufferLength) throw outOfRange("length", `<= ${bufferLength - offset}`, length);
}

function validateOffsetLengthWrite(offset: number, length: number, byteLength: number): void {
	if (offset > byteLength) throw outOfRange("offset", `<= ${byteLength}`, offset);
	if (length > byteLength - offset) throw outOfRange("length", `<= ${byteLength - offset}`, length);
	if (length < 0) throw outOfRange("length", ">= 0", length);
	validateInt32(length, "length", 0);
}

/**
 * The arguments of `fs.readSync` (`form` `"sync"`, `argc` counting those after `fd`) or of
 * `filehandle.read` (`"handle"`) as Node v26 converts them: `[buffer, offset, length,
 * position]`, the position -1 for the current one. The natives convert the common forms
 * themselves.
 */
export function readArgs(form: "sync" | "handle", argc: number, buffer: Dynamic, offsetOrOptions: Dynamic, length: Dynamic, position: Dynamic): Dynamic[] {
	let offset = offsetOrOptions;
	if (form === "sync") {
		validateBuffer(buffer);
		if (argc <= 2 || typeof offsetOrOptions === "object") {
			if (offsetOrOptions !== undefined) validateObject(offsetOrOptions, "options", kValidateObjectAllowNullable);
			({ offset = 0, length = buffer.byteLength - offset, position = null } = offsetOrOptions ?? {});
		}
		if (offset === undefined) offset = 0;
		else validateInteger(offset, "offset", 0);
		length |= 0;
	} else {
		if (!ArrayBuffer.isView(buffer)) {
			if (buffer !== undefined) validateObject(buffer, "options", kValidateObjectAllowNullable);
			({ buffer = Buffer.alloc(16384), offset = 0, length = buffer.byteLength - offset, position = null } = buffer ?? {});
			validateBuffer(buffer);
		}
		if (offset !== null && typeof offset === "object") {
			({ offset = 0, length = buffer.byteLength - offset, position = null } = offset);
		}
		if (offset == null) offset = 0;
		else validateInteger(offset, "offset", 0);
		length ??= buffer.byteLength - offset;
		length |= 0;
	}
	if (position == null) position = -1;
	else validatePosition(position, "position", length);
	if (length === 0) return [buffer, 0, 0, -1];
	if (buffer.byteLength === 0) throw invalidArgValue("buffer", buffer, "is empty and cannot be written");
	validateOffsetLengthRead(offset, length, buffer.byteLength);
	return [buffer, offset, length, position];
}

/** A write position as the binding takes it: a number's integer part, else -1 (the current position). */
function writePosition(position: Dynamic): number {
	return typeof position === "number" && Number.isFinite(position) ? Math.max(-1, Math.trunc(position)) : -1;
}

/**
 * The arguments of `fs.writeSync` (`"sync"`) or `filehandle.write` (`"handle"`) as Node v26
 * converts them: `[view, offset, length, position]`; a string becomes its bytes in the
 * encoding (UTF-8 for one the binding does not know).
 */
export function writeArgs(form: "sync" | "handle", buffer: Dynamic, offsetOrOptions: Dynamic, length: Dynamic, position: Dynamic): Dynamic[] {
	if (form === "handle" && buffer?.byteLength === 0) return [buffer, 0, 0, -1];
	let offset = offsetOrOptions;
	if (ArrayBuffer.isView(buffer)) {
		if (typeof offset === "object") ({ offset = 0, length = buffer.byteLength - offset, position = null } = offsetOrOptions ?? {});
		if (offset == null) offset = 0;
		else validateInteger(offset, "offset", 0);
		if (typeof length !== "number") length = buffer.byteLength - offset;
		validateOffsetLengthWrite(offset, length, buffer.byteLength);
		return [buffer, offset, length, writePosition(position)];
	}
	if (typeof buffer !== "string") throw invalidArgType("buffer", ["string", "Buffer", "TypedArray", "DataView"], buffer);
	if (typeof length === "string" && length.toLowerCase() === "hex" && buffer.length % 2 !== 0) {
		throw invalidArgValue("encoding", length, `is invalid for data of length ${buffer.length}`);
	}
	const bytes = Buffer.from(buffer, typeof length === "string" && Buffer.isEncoding(length) ? length : "utf8");
	return [bytes, 0, bytes.byteLength, writePosition(offset)];
}
