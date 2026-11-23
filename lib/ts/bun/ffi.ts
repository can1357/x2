// bun:ffi — Bun's foreign function interface, ported from Bun 1.4.4 (src/js/bun/ffi.ts) over
// the `internal:ffi` natives (crates/vm/src/js_runtime/ffi): `dlopen`, `linkSymbols`,
// `CFunction` and `cc` bind C functions as native functions that compiled code calls
// directly; `JSCallback` makes C function pointers that call JavaScript; `ptr`, `read`,
// `toArrayBuffer`, `toBuffer` and `CString` work on raw memory.
//
// Library objects are instances of the unexported class `FFI` (a prototype with only
// `close()`, the `symbols` getter and the `[object FFI]` tag); `dlopen` and `cc` bind
// `close` onto the instance, as Bun does.

import * as natives from "internal:ffi";
import { NodeError, NodeRangeError, NodeTypeError } from "internal:errors";
import { Buffer } from "node:buffer";
import { fileURLToPath } from "node:url";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

natives.init(NodeError, NodeTypeError, NodeRangeError);

/** FFI type names and their numeric codes; numeric-string keys map to themselves. */
export const FFIType = {
	"0": 0,
	"1": 1,
	"2": 2,
	"3": 3,
	"4": 4,
	"5": 5,
	"6": 6,
	"7": 7,
	"8": 8,
	"9": 9,
	"10": 10,
	"11": 11,
	"12": 12,
	"13": 13,
	"14": 14,
	"15": 15,
	"16": 16,
	"17": 17,
	bool: 11,
	c_int: 5,
	c_uint: 6,
	char: 0,
	"char*": 12,
	double: 9,
	f32: 10,
	f64: 9,
	float: 10,
	i16: 3,
	i32: 5,
	i64: 7,
	i8: 1,
	int: 5,
	int16_t: 3,
	int32_t: 5,
	int64_t: 7,
	int8_t: 1,
	isize: 7,
	u16: 4,
	u32: 6,
	u64: 8,
	u8: 2,
	uint16_t: 4,
	uint32_t: 6,
	uint64_t: 8,
	uint8_t: 2,
	usize: 8,
	"void*": 12,
	ptr: 12,
	pointer: 12,
	void: 13,
	cstring: 14,
	i64_fast: 15,
	u64_fast: 16,
	function: 17,
	callback: 17,
	fn: 17,
	napi_env: 18,
	napi_value: 19,
	buffer: 20,
	buffer_length: 21,
	buffer_bytelength: 21,
};

/** The platform's shared-library file extension. */
export const suffix = process.platform === "win32" ? "dll" : process.platform === "darwin" ? "dylib" : "so";

/** The address of a view's bytes (plus `byteOffset`), or the `TypeError` describing why not. */
export const ptr = (arg1: Dynamic, arg2?: Dynamic): Dynamic => natives.ptr(arg1, arg2);

/** An `ArrayBuffer` over raw memory; an optional finalizer frees it on collection. */
export const toArrayBuffer = natives.toArrayBuffer;

/** A `Buffer` over raw memory; an optional finalizer frees it on collection. */
export function toBuffer(pointer: Dynamic, ...rest: Dynamic[]): Buffer {
	// The native counts its arguments ("Missing argument", which finalizer is which).
	const buffer = arguments.length === 0 ? natives.toArrayBuffer() : natives.toArrayBuffer(pointer, ...rest);
	return new Buffer(buffer);
}

/** `CString(ptr, byteOffset?, byteLength?)`: the bytes at `ptr` as a string primitive. */
export const CString = natives.CString;

/** Readers of raw memory: `read.u8(ptr, byteOffset)` and friends. */
export const read = natives.read;

// ---------------------------------------------------------------------------------------
// JSCallback.
// ---------------------------------------------------------------------------------------

/** A C function pointer (`ptr`) that calls `cb` with the declared signature. */
export class JSCallback {
	declare readonly ptr: number | null;
	declare readonly threadsafe: boolean;
	#handle: Dynamic;

	constructor(cb: Dynamic, options: Dynamic) {
		this.#handle = natives.callback(options, cb, this);
	}

	[Symbol.toPrimitive](): number {
		const { ptr } = this;
		return typeof ptr === "number" ? ptr : 0;
	}

	close(): void {
		if (!(this instanceof JSCallback) || !(#handle in this)) {
			throw new TypeError("JSCallback.prototype.close called on an incompatible receiver");
		}
		natives.closeCallback(this.#handle, this);
	}

	[Symbol.dispose](): void {
		this.close();
	}
}

// ---------------------------------------------------------------------------------------
// Libraries.
// ---------------------------------------------------------------------------------------

/** A library: its native handle and symbols object. Its prototype carries only `close`,
 * `symbols` and the `FFI` tag, as Bun's does. */
class FFI {
	#handle: Dynamic;
	#symbols: Dynamic;

	constructor([handle, symbols]: Dynamic[]) {
		this.#handle = handle;
		this.#symbols = symbols;
	}

	close(): void {
		if (!(#handle in this)) {
			const name = (this as Dynamic)?.constructor?.name;
			const received = name ? `an instance of ${name}` : String(this);
			throw new TypeError(`Expected this to be instanceof FFI, but received ${received}`);
		}
		natives.close(this.#handle);
	}

	get symbols(): Dynamic {
		if (!(#handle in this)) throw new TypeError("The FFI.symbols getter can only be used on instances of FFI");
		return this.#symbols;
	}
}
delete (FFI.prototype as Dynamic).constructor;
Object.defineProperties(FFI.prototype, {
	close: { enumerable: true, configurable: false },
	symbols: { enumerable: true, configurable: false },
	[Symbol.toStringTag]: { value: "FFI", writable: false, enumerable: false, configurable: true },
});

/** A path, `file:` URL string, `URL`, or `Bun.file()` blob as a file path. */
function normalizePath(path: Dynamic): Dynamic {
	if (typeof path === "string" && path?.startsWith?.("file:")) {
		path = fileURLToPath(path);
	} else if (typeof path === "object" && path) {
		if (path instanceof URL) {
			path = fileURLToPath(path);
		} else if (typeof Blob !== "undefined" && path instanceof Blob) {
			path = (path as Dynamic).name;
		}
	}
	return path;
}

function nativeDLOpen(path: Dynamic, options: Dynamic): Dynamic {
	return new FFI(natives.dlopen(path, options));
}
// The raw native Bun exposes as `native.dlopen` is named `dlopen`, of length 1.
Object.defineProperty(nativeDLOpen, "name", { value: "dlopen" });
Object.defineProperty(nativeDLOpen, "length", { value: 1 });

/** Opens a shared library and binds the declared symbols. */
export function dlopen(path: Dynamic, options: Dynamic): Dynamic {
	path = normalizePath(path);
	const result = nativeDLOpen(path, options);
	// Bound, as in Bun: it was once usable unbound.
	result.close = result.close.bind(result);
	return result;
}

/** Binds functions at raw addresses (`ptr` in each declaration). */
export function linkSymbols(options: Dynamic): Dynamic {
	return new FFI(natives.linkSymbols(options));
}

let cFunctionI = 0;
function closeJSCFFICFunction(): void {}

/** A function at a raw address (`ptr`), with the declared signature. */
export function CFunction(options: Dynamic): Dynamic {
	const identifier = `CFunction${cFunctionI++}`;
	const fn = natives.cfunction(options, identifier);
	fn.close = closeJSCFFICFunction;
	return fn;
}

/** The C x2 generates for the declared symbols (or for a callback of the signature). */
export function viewSource(symbols: Dynamic, isCallback?: Dynamic): Dynamic {
	return natives.viewSource(symbols, isCallback);
}

function toCString(v: Dynamic): Dynamic {
	return v ? new CString(v) : null;
}

/** A `cstring`-returning `cc()` function, wrapped to return a string (Bun's `FFIBuilder`). */
function FFIBuilder(params: Dynamic[], functionToCall: Dynamic, name: string): Dynamic {
	let wrap: Dynamic;
	switch (params.length) {
		case 0:
			wrap = () => toCString(functionToCall());
			break;
		case 1:
			wrap = (arg1: Dynamic) => toCString(functionToCall(arg1));
			break;
		case 2:
			wrap = (arg1: Dynamic, arg2: Dynamic) => toCString(functionToCall(arg1, arg2));
			break;
		case 3:
			wrap = (arg1: Dynamic, arg2: Dynamic, arg3: Dynamic) => toCString(functionToCall(arg1, arg2, arg3));
			break;
		case 4:
			wrap = (arg1: Dynamic, arg2: Dynamic, arg3: Dynamic, arg4: Dynamic) =>
				toCString(functionToCall(arg1, arg2, arg3, arg4));
			break;
		case 5:
			wrap = (arg1: Dynamic, arg2: Dynamic, arg3: Dynamic, arg4: Dynamic, arg5: Dynamic) =>
				toCString(functionToCall(arg1, arg2, arg3, arg4, arg5));
			break;
		case 6:
			wrap = (arg1: Dynamic, arg2: Dynamic, arg3: Dynamic, arg4: Dynamic, arg5: Dynamic, arg6: Dynamic) =>
				toCString(functionToCall(arg1, arg2, arg3, arg4, arg5, arg6));
			break;
		case 7:
			wrap = (
				arg1: Dynamic,
				arg2: Dynamic,
				arg3: Dynamic,
				arg4: Dynamic,
				arg5: Dynamic,
				arg6: Dynamic,
				arg7: Dynamic,
			) => toCString(functionToCall(arg1, arg2, arg3, arg4, arg5, arg6, arg7));
			break;
		case 8:
			wrap = (
				arg1: Dynamic,
				arg2: Dynamic,
				arg3: Dynamic,
				arg4: Dynamic,
				arg5: Dynamic,
				arg6: Dynamic,
				arg7: Dynamic,
				arg8: Dynamic,
			) => toCString(functionToCall(arg1, arg2, arg3, arg4, arg5, arg6, arg7, arg8));
			break;
		case 9:
			wrap = (
				arg1: Dynamic,
				arg2: Dynamic,
				arg3: Dynamic,
				arg4: Dynamic,
				arg5: Dynamic,
				arg6: Dynamic,
				arg7: Dynamic,
				arg8: Dynamic,
				arg9: Dynamic,
			) => toCString(functionToCall(arg1, arg2, arg3, arg4, arg5, arg6, arg7, arg8, arg9));
			break;
		default:
			wrap = (...args: Dynamic[]) => toCString(functionToCall(...args));
			break;
	}
	Object.defineProperty(wrap, "name", { value: name });
	wrap.native = functionToCall;
	wrap.ptr = functionToCall.ptr;
	return wrap;
}

/** Compiles C sources with TinyCC and binds the declared symbols. */
export function cc(options: Dynamic): Dynamic {
	if (options === null || (typeof options !== "object" && typeof options !== "function")) {
		throw new Error("Expected options to be an object");
	}
	let path = options?.source;
	if (!path) {
		throw new Error("Expected source to be a string to a file path");
	}
	if (Array.isArray(path)) {
		for (let i = 0; i < path.length; i++) {
			path[i] = normalizePath(path[i]);
		}
	} else {
		path = normalizePath(path);
	}
	options.source = path;

	const result = new FFI(natives.cc(options)) as Dynamic;
	for (const key in result.symbols) {
		const symbol = result.symbols[key];
		const desc = options.symbols?.[key];
		if ((FFIType as Dynamic)[desc?.returns as string] === FFIType.cstring) {
			result.symbols[key] = FFIBuilder(
				desc.args ?? [],
				symbol,
				// In stack traces, "sqlite3_get_version() - sqlite3.so" reads better than the path.
				path.includes("/") ? `${key} (${path.split("/").pop()})` : `${key} (${path})`,
			);
		} else {
			result.symbols[key].native = result.symbols[key];
		}
	}
	result.close = result.close.bind(result);
	return result;
}

/** Bun's deprecated `native` namespace. */
export const native = {
	dlopen: nativeDLOpen,
	callback: () => {
		throw new Error("Deprecated. Use new JSCallback(options, fn) instead");
	},
};

export default {
	CFunction,
	CString,
	FFIType,
	JSCallback,
	dlopen,
	linkSymbols,
	native,
	ptr,
	read,
	suffix,
	toArrayBuffer,
	toBuffer,
	viewSource,
	cc,
};
