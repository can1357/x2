// internal:errors — Node-style coded errors (`err.code`, `TypeError [ERR_X]: msg`).
//
// Message texts and algorithms are ported from Node.js lib/internal/errors.js
// (ERR_INVALID_ARG_TYPE, ERR_INVALID_ARG_VALUE, ERR_OUT_OF_RANGE, ERR_MISSING_ARGS,
// SystemError, uvException, determineSpecificType, formatList) and the libuv
// error-message table.
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Shape: a coded error is an instance of a subclass of the JS base error whose
// class name is the base name, so `err.name === "TypeError"`,
// `err instanceof TypeError`, `String(err) === "TypeError [ERR_X]: msg"`, and Python
// tracebacks print `TypeError: msg`.

import { OSError } from "py:builtins";
import * as errno from "py:errno";
import * as posix from "py:posix";
import type * as Inspect from "internal:util/inspect";
import * as natives from "internal:modules";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `internal:util/inspect`, loaded when an error message first shows a value: the module
 * graph every Node module imports through `internal:errors` does not need it at start-up. */
let inspectModule: typeof Inspect.default | undefined;
function inspect(value: unknown, options?: Dynamic): string {
	return (inspectModule ??= natives.builtin("internal:util/inspect")).inspect(value, options);
}
function getConstructorName(value: unknown): string | null {
	return (inspectModule ??= natives.builtin("internal:util/inspect")).getConstructorName(value);
}

type ErrorBase = new (message?: string) => Error;

const JsError = Error;
const JsTypeError = TypeError;
const JsRangeError = RangeError;
const JsSyntaxError = SyntaxError;

export const NodeError = class Error extends JsError {
	code: string;
	constructor(code: string, message: string) {
		super(message);
		this.code = code;
	}
	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
};

export const NodeTypeError = class TypeError extends JsTypeError {
	code: string;
	constructor(code: string, message: string) {
		super(message);
		this.code = code;
	}
	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
};

export const NodeRangeError = class RangeError extends JsRangeError {
	code: string;
	constructor(code: string, message: string) {
		super(message);
		this.code = code;
	}
	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
};

export const NodeSyntaxError = class SyntaxError extends JsSyntaxError {
	code: string;
	constructor(code: string, message: string) {
		super(message);
		this.code = code;
	}
	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
};

/**
 * Creates a Node-style error: an instance of `Base` (Error, TypeError, RangeError or
 * SyntaxError) carrying `code`, whose `toString()` is `Name [code]: message`.
 * Any other `Base` is constructed directly and gets an own `code` property.
 */
export function codedError(code: string, message: string, Base: ErrorBase = JsError): Error {
	if (Base === JsTypeError) return new NodeTypeError(code, message);
	if (Base === JsRangeError) return new NodeRangeError(code, message);
	if (Base === JsError) return new NodeError(code, message);
	if (Base === JsSyntaxError) return new NodeSyntaxError(code, message);
	const err: Dynamic = new Base(message);
	err.code = code;
	return err;
}

const kTypes = ["string", "function", "number", "object", "Function", "Object", "boolean", "bigint", "symbol"];
const classRegExp = /^[A-Z][a-zA-Z0-9]*$/;

/** `formatList(["a", "b", "c"], "or")` → `a, b, or c`. */
export function formatList(array: string[], type = "and"): string {
	switch (array.length) {
		case 0:
			return "";
		case 1:
			return `${array[0]}`;
		case 2:
			return `${array[0]} ${type} ${array[1]}`;
		case 3:
			return `${array[0]}, ${array[1]}, ${type} ${array[2]}`;
		default:
			return `${array.slice(0, -1).join(", ")}, ${type} ${array[array.length - 1]}`;
	}
}

/** Node's description of a received value, e.g. `type number (1)`, `an instance of Map`. */
export function determineSpecificType(value: Dynamic): string {
	if (value === null) return "null";
	if (value === undefined) return "undefined";
	switch (typeof value) {
		case "bigint":
			return `type bigint (${value}n)`;
		case "number":
			if (value === 0) return 1 / value === -Infinity ? "type number (-0)" : "type number (0)";
			if (value !== value) return "type number (NaN)";
			if (value === Infinity) return "type number (Infinity)";
			if (value === -Infinity) return "type number (-Infinity)";
			return `type number (${value})`;
		case "boolean":
			return value ? "type boolean (true)" : "type boolean (false)";
		case "symbol":
			return `type symbol (${String(value)})`;
		case "function":
			return `function ${typeof value.name === "string" ? value.name : String(value.__name__ ?? "")}`;
		case "object": {
			const constructor = getConstructorName(value);
			if (constructor !== null) return `an instance of ${constructor}`;
			return `${inspect(value, { depth: -1 })}`;
		}
		case "string": {
			let text: string = value;
			if (text.length > 28) text = `${text.slice(0, 25)}...`;
			if (text.indexOf("'") === -1) return `type string ('${text}')`;
			return `type string (${JSON.stringify(text)})`;
		}
		default: {
			let inspected = inspect(value, { colors: false });
			if (inspected.length > 28) inspected = `${inspected.slice(0, 25)}...`;
			return `type ${typeof value} (${inspected})`;
		}
	}
}

/** ERR_INVALID_ARG_TYPE. `expected` entries are type names (`string`), class names (`Buffer`) or descriptions. */
export function invalidArgType(name: string, expected: string | string[], actual: unknown): Error {
	const expectedList = Array.isArray(expected) ? expected : [expected];
	let msg = "The ";
	if (name.endsWith(" argument")) {
		msg += `${name} `;
	} else {
		const type = name.includes(".") ? "property" : "argument";
		msg += `"${name}" ${type} `;
	}
	msg += "must be ";
	const types: string[] = [];
	const instances: string[] = [];
	const other: string[] = [];
	for (const value of expectedList) {
		if (kTypes.includes(value)) types.push(value.toLowerCase());
		else if (classRegExp.test(value)) instances.push(value);
		else other.push(value);
	}
	if (instances.length > 0) {
		const pos = types.indexOf("object");
		if (pos !== -1) {
			types.splice(pos, 1);
			instances.push("Object");
		}
	}
	if (types.length > 0) {
		msg += `${types.length > 1 ? "one of type" : "of type"} ${formatList(types, "or")}`;
		if (instances.length > 0 || other.length > 0) msg += " or ";
	}
	if (instances.length > 0) {
		msg += `an instance of ${formatList(instances, "or")}`;
		if (other.length > 0) msg += " or ";
	}
	if (other.length > 0) {
		if (other.length > 1) {
			msg += `one of ${formatList(other, "or")}`;
		} else {
			if (other[0].toLowerCase() !== other[0]) msg += "an ";
			msg += `${other[0]}`;
		}
	}
	msg += `. Received ${determineSpecificType(actual)}`;
	return codedError("ERR_INVALID_ARG_TYPE", msg, JsTypeError);
}

/** ERR_INVALID_ARG_VALUE (`Base` is TypeError, or RangeError for range-like checks). */
export function invalidArgValue(name: string, value: unknown, reason = "is invalid", Base: ErrorBase = JsTypeError): Error {
	let inspected = inspect(value);
	if (inspected.length > 128) inspected = `${inspected.slice(0, 128)}...`;
	const type = name.includes(".") ? "property" : "argument";
	return codedError("ERR_INVALID_ARG_VALUE", `The ${type} '${name}' ${reason}. Received ${inspected}`, Base);
}

function addNumericalSeparator(val: string): string {
	let res = "";
	let i = val.length;
	const start = val[0] === "-" ? 1 : 0;
	for (; i >= start + 4; i -= 3) res = `_${val.slice(i - 3, i)}${res}`;
	return `${val.slice(0, i)}${res}`;
}

/** ERR_OUT_OF_RANGE: `The value of "${name}" is out of range. It must be ${range}. Received ${input}`. */
export function outOfRange(name: string, range: string, input: Dynamic, replaceDefaultBoolean = false): Error {
	let msg = replaceDefaultBoolean ? name : `The value of "${name}" is out of range.`;
	let received: string;
	if (Number.isInteger(input) && Math.abs(input) > 2 ** 32) {
		received = addNumericalSeparator(String(input));
	} else if (typeof input === "bigint") {
		received = String(input);
		// Mixed BigInt/Number relational comparison is exact in JS.
		if (input > 2 ** 32 || input < -(2 ** 32)) received = addNumericalSeparator(received);
		received += "n";
	} else {
		received = inspect(input);
	}
	msg += ` It must be ${range}. Received ${received}`;
	return codedError("ERR_OUT_OF_RANGE", msg, JsRangeError);
}

/** ERR_MISSING_ARGS: each entry is a name or an array of alternative names. */
export function missingArgs(...args: (string | string[])[]): Error {
	const wrap = (a: string) => `"${a}"`;
	const names = args.map((a) => (Array.isArray(a) ? a.map(wrap).join(" or ") : wrap(a)));
	return codedError("ERR_MISSING_ARGS", `The ${formatList(names)} argument${args.length > 1 ? "s" : ""} must be specified`, JsTypeError);
}

/** ERR_INVALID_RETURN_VALUE. */
export function invalidReturnValue(input: string, name: string, value: unknown): Error {
	return codedError(
		"ERR_INVALID_RETURN_VALUE",
		`Expected ${input} to be returned from the "${name}" function but got ${determineSpecificType(value)}.`,
		JsTypeError,
	);
}

/** ERR_AMBIGUOUS_ARGUMENT. */
export function ambiguousArgument(name: string, reason: string): Error {
	return codedError("ERR_AMBIGUOUS_ARGUMENT", `The "${name}" argument is ambiguous. ${reason}`, JsTypeError);
}

/** ERR_UNKNOWN_ENCODING. */
export function unknownEncoding(encoding: unknown): Error {
	// Node formats the value with `%s`: an object through `inspect`.
	const shown = typeof encoding === "object" && encoding !== null ? inspect(encoding, { depth: 0 }) : String(encoding);
	return codedError("ERR_UNKNOWN_ENCODING", `Unknown encoding: ${shown}`, JsTypeError);
}

/** ERR_UNKNOWN_SIGNAL. */
export function unknownSignal(signal: unknown): Error {
	return codedError("ERR_UNKNOWN_SIGNAL", `Unknown signal: ${signal}`, JsTypeError);
}

/** ERR_INVALID_THIS. */
export function invalidThis(type: string): Error {
	return codedError("ERR_INVALID_THIS", `Value of "this" must be of type ${type}`, JsTypeError);
}

/** ERR_METHOD_NOT_IMPLEMENTED. */
export function methodNotImplemented(method: string): Error {
	return codedError("ERR_METHOD_NOT_IMPLEMENTED", `The ${method} method is not implemented`, JsError);
}

/** ERR_UNHANDLED_ERROR; `err` is the already-stringified unhandled value. */
export function unhandledError(err?: string): Error {
	const msg = "Unhandled error.";
	return codedError("ERR_UNHANDLED_ERROR", err === undefined ? msg : `${msg} (${err})`, JsError);
}

/** libuv's `uv_strerror` texts, keyed by error name. */
const uvMessages: { [code: string]: string } = {
	E2BIG: "argument list too long",
	EACCES: "permission denied",
	EADDRINUSE: "address already in use",
	EADDRNOTAVAIL: "address not available",
	EAFNOSUPPORT: "address family not supported",
	EAGAIN: "resource temporarily unavailable",
	EAI_ADDRFAMILY: "address family not supported",
	EAI_AGAIN: "temporary failure",
	EAI_BADFLAGS: "bad ai_flags value",
	EAI_BADHINTS: "invalid value for hints",
	EAI_CANCELED: "request canceled",
	EAI_FAIL: "permanent failure",
	EAI_FAMILY: "ai_family not supported",
	EAI_MEMORY: "out of memory",
	EAI_NODATA: "no address",
	EAI_NONAME: "unknown node or service",
	EAI_OVERFLOW: "argument buffer overflow",
	EAI_PROTOCOL: "resolved protocol is unknown",
	EAI_SERVICE: "service not available for socket type",
	EAI_SOCKTYPE: "socket type not supported",
	EALREADY: "connection already in progress",
	EBADF: "bad file descriptor",
	EBUSY: "resource busy or locked",
	ECANCELED: "operation canceled",
	ECHARSET: "invalid Unicode character",
	ECONNABORTED: "software caused connection abort",
	ECONNREFUSED: "connection refused",
	ECONNRESET: "connection reset by peer",
	EDESTADDRREQ: "destination address required",
	EEXIST: "file already exists",
	EFAULT: "bad address in system call argument",
	EFBIG: "file too large",
	EHOSTUNREACH: "host is unreachable",
	EINTR: "interrupted system call",
	EINVAL: "invalid argument",
	EIO: "i/o error",
	EISCONN: "socket is already connected",
	EISDIR: "illegal operation on a directory",
	ELOOP: "too many symbolic links encountered",
	EMFILE: "too many open files",
	EMSGSIZE: "message too long",
	ENAMETOOLONG: "name too long",
	ENETDOWN: "network is down",
	ENETUNREACH: "network is unreachable",
	ENFILE: "file table overflow",
	ENOBUFS: "no buffer space available",
	ENODEV: "no such device",
	ENOENT: "no such file or directory",
	ENOMEM: "not enough memory",
	ENONET: "machine is not on the network",
	ENOPROTOOPT: "protocol not available",
	ENOSPC: "no space left on device",
	ENOSYS: "function not implemented",
	ENOTCONN: "socket is not connected",
	ENOTDIR: "not a directory",
	ENOTEMPTY: "directory not empty",
	ENOTSOCK: "socket operation on non-socket",
	ENOTSUP: "operation not supported on socket",
	EOVERFLOW: "value too large for defined data type",
	EPERM: "operation not permitted",
	EPIPE: "broken pipe",
	EPROTO: "protocol error",
	EPROTONOSUPPORT: "protocol not supported",
	EPROTOTYPE: "protocol wrong type for socket",
	ERANGE: "result too large",
	EROFS: "read-only file system",
	ESHUTDOWN: "cannot send after transport endpoint shutdown",
	ESPIPE: "invalid seek",
	ESRCH: "no such process",
	ETIMEDOUT: "connection timed out",
	ETXTBSY: "text file is busy",
	EXDEV: "cross-device link not permitted",
	UNKNOWN: "unknown error",
	EOF: "end of file",
	ENXIO: "no such device or address",
	EMLINK: "too many links",
	EHOSTDOWN: "host is down",
	EREMOTEIO: "remote I/O error",
	ENOTTY: "inappropriate ioctl for device",
	EFTYPE: "inappropriate file type or format",
	EILSEQ: "illegal byte sequence",
	ESOCKTNOSUPPORT: "socket type not supported",
	ENODATA: "no data available",
	EUNATCH: "protocol driver not attached",
	ENOEXEC: "exec format error"
};

/** `[code, message]` for a POSIX errno, using libuv's message table (`os.strerror` otherwise). */
export function uvErrmapGet(errnoValue: number): [string, string] {
	const name = errno.errorcode[errnoValue];
	const code = typeof name === "string" ? name : "UNKNOWN";
	const known = uvMessages[code];
	if (known !== undefined) return [code, known];
	const text = String(posix.strerror(errnoValue));
	return [code, text.length > 0 ? text[0].toLowerCase() + text.slice(1) : text];
}

/**
 * libuv's own codes for errors the platform has no errno for (`uv/errno.h`); every
 * other `uvMessages` entry uses the negated platform errno.
 */
const uvFallbackErrno: { [code: string]: number } = {
	EAI_ADDRFAMILY: -3000, EAI_AGAIN: -3001, EAI_BADFLAGS: -3002, EAI_CANCELED: -3003, EAI_FAIL: -3004,
	EAI_FAMILY: -3005, EAI_MEMORY: -3006, EAI_NODATA: -3007, EAI_NONAME: -3008, EAI_OVERFLOW: -3009,
	EAI_SERVICE: -3010, EAI_SOCKTYPE: -3011, EAI_BADHINTS: -3013, EAI_PROTOCOL: -3014,
	EOF: -4095, UNKNOWN: -4094, E2BIG: -4093, EACCES: -4092, EADDRINUSE: -4091, EADDRNOTAVAIL: -4090,
	EAFNOSUPPORT: -4089, EAGAIN: -4088, EALREADY: -4084, EBADF: -4083, EBUSY: -4082, ECANCELED: -4081,
	ECHARSET: -4080, ECONNABORTED: -4079, ECONNREFUSED: -4078, ECONNRESET: -4077, EDESTADDRREQ: -4076,
	EEXIST: -4075, EFAULT: -4074, EHOSTUNREACH: -4073, EINTR: -4072, EINVAL: -4071, EIO: -4070,
	EISCONN: -4069, EISDIR: -4068, ELOOP: -4067, EMFILE: -4066, EMSGSIZE: -4065, ENAMETOOLONG: -4064,
	ENETDOWN: -4063, ENETUNREACH: -4062, ENFILE: -4061, ENOBUFS: -4060, ENODEV: -4059, ENOENT: -4058,
	ENOMEM: -4057, ENONET: -4056, ENOSPC: -4055, ENOSYS: -4054, ENOTCONN: -4053, ENOTDIR: -4052,
	ENOTEMPTY: -4051, ENOTSOCK: -4050, ENOTSUP: -4049, EPERM: -4048, EPIPE: -4047, EPROTO: -4046,
	EPROTONOSUPPORT: -4045, EPROTOTYPE: -4044, EROFS: -4043, ESHUTDOWN: -4042, ESPIPE: -4041, ESRCH: -4040,
	ETIMEDOUT: -4039, ETXTBSY: -4038, EXDEV: -4037, EFBIG: -4036, ENOPROTOOPT: -4035, ERANGE: -4034,
	ENXIO: -4033, EMLINK: -4032, EHOSTDOWN: -4031, EREMOTEIO: -4030, ENOTTY: -4029, EFTYPE: -4028,
	EILSEQ: -4027, EOVERFLOW: -4026, ESOCKTNOSUPPORT: -4025, ENODATA: -4024, EUNATCH: -4023, ENOEXEC: -4022,
};

/** libuv's error map (`util.getSystemErrorMap()`): negative error number → `[code, message]`, in libuv order. */
export function uvErrorMap(): Map<number, [string, string]> {
	const map = new Map<number, [string, string]>();
	for (const code in uvMessages) {
		const platform = errno[code];
		map.set(typeof platform === "number" ? -platform : uvFallbackErrno[code], [code, uvMessages[code]]);
	}
	return map;
}

let resolverErrors: Map<number, [string, string]> | undefined;

/** Node calls libuv's no-name/no-data errors ENOTFOUND; preserve the underlying errno. */
export function lookupErrorCode(status: number): string {
	if (status === -3008 || status === -3007) return "ENOTFOUND";
	return (resolverErrors ??= uvErrorMap()).get(status)?.[0] ?? "UNKNOWN";
}

/** Node's `AbortError`: `name` `AbortError`, `code` `ABORT_ERR`. */
export class AbortError extends JsError {
	code: string;
	constructor(message = "The operation was aborted", options?: { cause?: unknown }) {
		super(message, options);
		this.code = "ABORT_ERR";
		this.name = "AbortError";
	}
}

/** Context of a SystemError (`err.info`). */
export interface SystemErrorContext {
	errno: number;
	code: string;
	message: string;
	syscall: string;
	path?: string;
	dest?: string;
}

/**
 * ERR_SYSTEM_ERROR: `A system error occurred: ${syscall} returned ${code} (${message})`.
 * `name` is `SystemError`; `info` is the context; `errno`/`syscall`/`path`/`dest` are copied
 * from it (Node keeps them as accessors over `info`).
 */
export class SystemError extends JsError {
	code: string;
	info: SystemErrorContext;
	errno: number;
	syscall: string;
	path?: string;
	dest?: string;
	constructor(context: SystemErrorContext) {
		let message = `A system error occurred: ${context.syscall} returned ${context.code} (${context.message})`;
		if (context.path !== undefined) message += ` ${context.path}`;
		if (context.dest !== undefined) message += ` => ${context.dest}`;
		super(message);
		this.name = "SystemError";
		this.code = "ERR_SYSTEM_ERROR";
		this.info = context;
		this.errno = context.errno;
		this.syscall = context.syscall;
		if (context.path !== undefined) this.path = context.path;
		if (context.dest !== undefined) this.dest = context.dest;
	}
	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
}

/** SystemError for a Python `OSError` raised by `syscall`; other values are rethrown unchanged. */
export function systemErrorFrom(e: unknown, syscall: string): SystemError {
	if (!(e instanceof OSError)) throw e;
	const errnoValue: number = (e as Dynamic).errno;
	const [code, message] = uvErrmapGet(errnoValue);
	return new SystemError({ errno: -errnoValue, code, message, syscall });
}

/**
 * Throws the Node exception for a Python `OSError` raised by a filesystem-style call:
 * `${code}: ${uvMessage}, ${syscall} '${path}'[ -> '${dest}']` with `errno` (negative),
 * `code`, `syscall`, `path?`, `dest?`. Non-OSError values are rethrown unchanged.
 */
export function uvException(e: unknown, syscall: string, path?: string, dest?: string): never {
	if (!(e instanceof OSError)) throw e;
	const errnoValue: number = (e as Dynamic).errno;
	const [code, uvmsg] = uvErrmapGet(errnoValue);
	let message = `${code}: ${uvmsg}, ${syscall}`;
	if (path !== undefined) message += ` '${path}'`;
	if (dest !== undefined) message += ` -> '${dest}'`;
	const err: Dynamic = new JsError(message);
	err.errno = -errnoValue;
	err.code = code;
	err.syscall = syscall;
	if (path !== undefined) err.path = path;
	if (dest !== undefined) err.dest = dest;
	throw err;
}

export default {
	NodeError,
	NodeTypeError,
	NodeRangeError,
	NodeSyntaxError,
	SystemError,
	AbortError,
	codedError,
	formatList,
	determineSpecificType,
	invalidArgType,
	invalidArgValue,
	outOfRange,
	missingArgs,
	invalidReturnValue,
	ambiguousArgument,
	unknownEncoding,
	unknownSignal,
	invalidThis,
	methodNotImplemented,
	unhandledError,
	uvErrmapGet,
	uvErrorMap,
	systemErrorFrom,
	uvException,
};
