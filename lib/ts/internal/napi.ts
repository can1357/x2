// internal:napi — the JavaScript half of Node-API (crates/napi): `process.dlopen`, and the
// operations the C API performs with JavaScript semantics (functions and classes made from C
// callbacks, property definition and enumeration, typed arrays, buffers, dates, symbols,
// errors). crates/napi calls these exports; `internal:napi-natives` is its Rust side.

import * as natives from "internal:napi-natives";
import { Buffer } from "node:buffer";
import { codedError } from "internal:errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** `os.constants.dlopen.RTLD_LAZY`, `process.dlopen`'s default flags. */
const RTLD_LAZY = 1;

/** `process.dlopen(module, filename[, flags])`: loads the Node-API addon at `filename` into `module.exports`. */
export function dlopen(...args: Dynamic[]): void {
	if (natives.addonsDisabled()) {
		throw codedError("ERR_DLOPEN_DISABLED", "Cannot load native addon because loading addons is disabled.");
	}
	if (args.length < 2) throw new TypeError("dlopen requires 2 arguments");
	const [module, filename, flags] = args;
	if (module === null || (typeof module !== "object" && typeof module !== "function")) {
		throw new TypeError("dlopen requires an object as first argument");
	}
	if (module.exports === undefined) throw new TypeError("dlopen requires an object with an exports property");
	let path = String(filename);
	if (path === "") throw new TypeError("dlopen requires a non-empty string as the second argument");
	if (path.startsWith("file://")) {
		let url: Dynamic;
		try {
			url = new URL(path);
		} catch {
			throw new TypeError("invalid file: URL passed to dlopen");
		}
		path = decodeURIComponent(url.pathname);
	}
	natives.loadAddon(module, path, flags === undefined ? RTLD_LAZY : Number(flags) | 0);
}

/**
 * A function whose calls run the C callback `record` describes (`napi_create_function`).
 * The runtime recognizes these closures by their code and runs a positional call's callback
 * directly (`napi_api::direct_call`), without this frame and its rest array; the body
 * serves any other entry.
 */
export function makeFunction(call: Dynamic, record: Dynamic, name: string): Dynamic {
	const f = function (...args: Dynamic[]) {
		return call(record, this, args);
	};
	Object.defineProperty(f, "name", { value: name, configurable: true });
	return f;
}

/** `Object.defineProperty` from a `napi_property_descriptor` (`attributes`: writable 1, enumerable 2, configurable 4). */
export function defineProperty(
	target: Dynamic,
	key: Dynamic,
	value: Dynamic,
	getter: Dynamic,
	setter: Dynamic,
	attributes: number,
): void {
	const descriptor: Dynamic = {
		enumerable: (attributes & 2) !== 0,
		configurable: (attributes & 4) !== 0,
	};
	if (getter !== undefined || setter !== undefined) {
		if (getter !== undefined) descriptor.get = getter;
		if (setter !== undefined) descriptor.set = setter;
	} else {
		descriptor.value = value;
		descriptor.writable = (attributes & 1) !== 0;
	}
	Object.defineProperty(target, key, descriptor);
}

/** Whether `key` is a canonical array index (`"0"`, `"17"`, not `"01"`). */
function isIndex(key: string): boolean {
	if (key.length === 0 || key.length > 10) return false;
	const n = Number(key);
	return Number.isInteger(n) && n >= 0 && n < 4294967295 && String(n) === key;
}

/**
 * `napi_get_all_property_names`: the keys of `object` (and its prototypes unless `ownOnly`)
 * passing `filter` (writable 1, enumerable 2, configurable 4, skip strings 8, skip symbols 16),
 * index keys as numbers unless `numbersToStrings`.
 */
export function propertyNames(object: Dynamic, ownOnly: boolean, filter: number, numbersToStrings: boolean): Dynamic[] {
	const out: Dynamic[] = [];
	const seen = new Set<Dynamic>();
	let current: Dynamic = object;
	while (current !== null && current !== undefined) {
		for (const key of Reflect.ownKeys(current)) {
			if (seen.has(key)) continue;
			seen.add(key);
			const isString = typeof key === "string";
			if (isString ? (filter & 8) !== 0 : (filter & 16) !== 0) continue;
			if ((filter & 7) !== 0) {
				const descriptor: Dynamic = Reflect.getOwnPropertyDescriptor(current, key);
				if (descriptor === undefined) continue;
				if ((filter & 1) !== 0 && !descriptor.writable) continue;
				if ((filter & 2) !== 0 && !descriptor.enumerable) continue;
				if ((filter & 4) !== 0 && !descriptor.configurable) continue;
			}
			out.push(isString && !numbersToStrings && isIndex(key as string) ? Number(key) : key);
		}
		if (ownOnly) break;
		current = Object.getPrototypeOf(current);
	}
	return out;
}

/** `node_api_create_object_with_properties`. */
export function objectWithProperties(prototype: Dynamic, names: Dynamic[], values: Dynamic[]): Dynamic {
	const object = Object.create(prototype);
	for (let i = 0; i < names.length; i++) object[names[i]] = values[i];
	return object;
}

export function getPrototype(object: Dynamic): Dynamic {
	return Object.getPrototypeOf(object);
}

export function setPrototype(object: Dynamic, prototype: Dynamic): void {
	Object.setPrototypeOf(object, prototype);
}

export function hasOwn(object: Dynamic, key: Dynamic): boolean {
	return Object.prototype.hasOwnProperty.call(object, key);
}

export function freeze(object: Dynamic): void {
	Object.freeze(object);
}

export function seal(object: Dynamic): void {
	Object.seal(object);
}

/** `ToObject`. */
export function toObject(value: Dynamic): Dynamic {
	if (value === null || value === undefined) throw new TypeError("Cannot convert undefined or null to object");
	return Object(value);
}

export function symbol(description: Dynamic): Dynamic {
	return description === undefined ? Symbol() : Symbol(description);
}

export function symbolFor(key: string): Dynamic {
	return Symbol.for(key);
}

export function date(time: number): Dynamic {
	return new Date(time);
}

const errorClasses: Dynamic[] = [Error, TypeError, RangeError, SyntaxError];

/** `napi_create_error` and friends: `new Error(message)` of `kind` (0 Error, 1 TypeError, 2 RangeError, 3 SyntaxError) with an own `code` when given. */
export function createError(kind: number, message: Dynamic, code: Dynamic): Dynamic {
	const error: Dynamic = new errorClasses[kind](message);
	if (code !== undefined) error.code = code;
	return error;
}

/** `codedError` for the Rust side (`ERR_DLOPEN_FAILED`). */
export function codedFailure(code: string, message: string): Dynamic {
	return codedError(code, message);
}

const typedArrayClasses: Dynamic[] = [
	Int8Array, Uint8Array, Uint8ClampedArray, Int16Array, Uint16Array, Int32Array, Uint32Array,
	Float32Array, Float64Array, BigInt64Array, BigUint64Array, Float16Array,
];

/** `napi_create_typedarray`; `kind` is a `napi_typedarray_type`. */
export function typedArray(kind: number, buffer: Dynamic, byteOffset: number, length: number): Dynamic {
	return new typedArrayClasses[kind](buffer, byteOffset, length);
}

export function dataView(buffer: Dynamic, byteOffset: number, byteLength: number): Dynamic {
	return new DataView(buffer, byteOffset, byteLength);
}

export function arrayBuffer(byteLength: number): Dynamic {
	return new ArrayBuffer(byteLength);
}

export function sharedArrayBuffer(byteLength: number): Dynamic {
	return new SharedArrayBuffer(byteLength);
}

/** `napi_create_buffer`: a fresh, unpooled `Buffer` of `size` bytes. */
export function buffer(size: number): Dynamic {
	return Buffer.allocUnsafeSlow(size);
}

/** A `Buffer` viewing `byteLength` bytes of `arrayBuffer` from `byteOffset`. */
export function bufferView(arrayBuffer: Dynamic, byteOffset: number, byteLength: number): Dynamic {
	return Buffer.from(arrayBuffer, byteOffset, byteLength);
}

/** `napi_run_script`: indirect `eval`, in the global scope. */
export function runScript(source: string): Dynamic {
	return (0, eval)(source);
}
