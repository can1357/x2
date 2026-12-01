// internal:webassembly — the standard `WebAssembly` namespace of the WebAssembly JS API over
// the native `wasm` module (the same compiled modules, instances, memories, tables and
// globals Python uses).
//
// - Values convert as the JS API specifies: `i32` by `ToInt32`, `i64` to and from BigInt,
//   `f32`/`f64` by `ToNumber`; `externref` passes any value; `funcref` is `null` or an opaque
//   `wasm.FuncRef` read from a table or global. `v128` has no JS value: calling an exported
//   function or a JS import whose signature has a `v128`, creating a `v128` `Global` from JS
//   and reading or writing an exported `v128` global's `value` throw `TypeError`; a Number or
//   BigInt given for a `v128` global import is a `LinkError`.
// - `Memory.prototype.buffer` is the native zero-copy `ArrayBuffer` over the linear memory;
//   growth (from JS, Python or the module itself) detaches it.
// - `compile`/`instantiate` compile synchronously and settle their promises with the
//   result. Shared memories, the streaming variants and functions as `funcref` table
//   entries are not supported: they throw `TypeError`.
// - Native failures become `WebAssembly.CompileError`, `LinkError` or `RuntimeError` (a
//   trap; its `code` names it). An exception thrown by an imported JS function propagates
//   unchanged.

import * as codec from "internal:buffer";
import * as builtins from "py:builtins";
import * as wasm from "py:wasm";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type ValueType = "i32" | "i64" | "f32" | "f64" | "v128" | "externref" | "funcref";
type ExternKind = "function" | "table" | "memory" | "global";

export class CompileError extends Error {
	constructor(message?: string) {
		super(message);
		this.name = "CompileError";
	}
}

export class LinkError extends Error {
	constructor(message?: string) {
		super(message);
		this.name = "LinkError";
	}
}

export class RuntimeError extends Error {
	constructor(message?: string) {
		super(message);
		this.name = "RuntimeError";
	}
}

/** Rethrows a native `wasm` failure as its JS API error; other exceptions unchanged. */
function rethrow(error: unknown): never {
	if (error instanceof wasm.CompileError) throw new CompileError(builtins.str(error));
	if (error instanceof wasm.LinkError) throw new LinkError(builtins.str(error));
	if (error instanceof wasm.TrapError) {
		const trap: Dynamic = new RuntimeError(builtins.str(error));
		trap.code = (error as Dynamic).code;
		throw trap;
	}
	throw error;
}

/** The value type a JS API descriptor names (`anyfunc` is the old name of `funcref`). */
function valueType(name: unknown): ValueType {
	switch (name) {
		case "i32":
		case "i64":
		case "f32":
		case "f64":
		case "v128":
		case "externref":
		case "funcref":
			return name;
		case "anyfunc":
			return "funcref";
		default:
			throw new TypeError(`Invalid WebAssembly value type: ${String(name)}`);
	}
}

/** The `TypeError` for a `v128` crossing the JS boundary, which the JS API forbids. */
function v128Error(where: string): TypeError {
	return new TypeError(`${where}: a v128 value cannot be passed to or from JavaScript`);
}

/** `ToWebAssemblyValue`. */
function toWasm(type: ValueType, value: unknown): Dynamic {
	switch (type) {
		case "v128":
			throw v128Error("WebAssembly");
		case "i32":
			return Number(value) | 0;
		case "i64":
			if (typeof value === "number") throw new TypeError("Cannot convert a Number to a BigInt");
			return BigInt.asIntN(64, BigInt(value as Dynamic));
		case "f32":
		case "f64":
			return Number(value);
		case "externref":
			return value;
		case "funcref":
			if (value === null || value instanceof wasm.FuncRef) return value;
			throw new TypeError("A funcref must be null or a reference read from a table or global");
	}
}

/** `ToJSValue`. */
function fromWasm(type: ValueType, value: Dynamic): unknown {
	if (type === "v128") throw v128Error("WebAssembly");
	return type === "i64" ? BigInt(value) : value;
}

/** A natural number argument (`initial`, `maximum`, an index or a delta). */
function index(value: unknown, what: string): number {
	const number = Number(value);
	if (!Number.isInteger(number) || number < 0 || number > 0xffffffff) {
		throw new TypeError(`WebAssembly: ${what} must be an integer between 0 and 2^32-1`);
	}
	return number;
}

/** The `ArrayBuffer`/view bytes a module is compiled from (zero copy). */
function bufferSource(bytes: unknown): Dynamic {
	if (ArrayBuffer.isView(bytes) || bytes instanceof ArrayBuffer || bytes instanceof SharedArrayBuffer) return bytes;
	throw new TypeError("WebAssembly: the first argument must be an ArrayBuffer or a typed array");
}

/** Reads an unsigned LEB128 at `at[0]`, advancing it. */
function leb128(bytes: Uint8Array, at: number[]): number {
	let result = 0;
	let shift = 0;
	for (;;) {
		const byte = bytes[at[0]++];
		if (byte === undefined) throw new CompileError("unexpected end of the module");
		result += (byte & 0x7f) * 2 ** shift;
		if (byte < 0x80) return result;
		shift += 7;
	}
}

/** The custom sections of a validated binary, by name, as fresh `ArrayBuffer`s. */
function customSections(source: Dynamic): Map<string, ArrayBuffer[]> {
	const bytes = ArrayBuffer.isView(source)
		? new Uint8Array(source.buffer, source.byteOffset, source.byteLength)
		: new Uint8Array(source);
	const sections = new Map<string, ArrayBuffer[]>();
	const at = [8];
	while (at[0] < bytes.length) {
		const id = bytes[at[0]++];
		const size = leb128(bytes, at);
		const end = at[0] + size;
		if (id === 0) {
			const length = leb128(bytes, at);
			const name: string = codec.decodeUtf8(bytes, at[0], at[0] + length, false, false);
			const payload = bytes.slice(at[0] + length, end).buffer;
			const list = sections.get(name);
			if (list === undefined) sections.set(name, [payload]);
			else list.push(payload);
		}
		at[0] = end;
	}
	return sections;
}

const KINDS: Record<string, ExternKind> = { func: "function", table: "table", memory: "memory", global: "global" };

/** Marks a facade constructor call that adopts an existing native object. */
const ADOPT = Symbol("adopt");

/** The native object behind a facade `Memory`, `Table` or `Global`, or an exported function. */
const kNative = Symbol("WebAssembly.native");

export class Module {
	readonly [kNative]: Dynamic;
	#sections: Map<string, ArrayBuffer[]>;

	constructor(bytes: unknown) {
		const source = bufferSource(bytes);
		try {
			this[kNative] = new wasm.Module(source);
		} catch (error) {
			rethrow(error);
		}
		this.#sections = customSections(source);
	}

	static exports(module: Module): { name: string; kind: ExternKind }[] {
		const out = [];
		for (const [name, kind] of moduleNative(module).exports) out.push({ name, kind: KINDS[kind] });
		return out;
	}

	static imports(module: Module): { module: string; name: string; kind: ExternKind }[] {
		const out = [];
		for (const [from, name, kind] of moduleNative(module).imports) out.push({ module: from, name, kind: KINDS[kind] });
		return out;
	}

	static customSections(module: Module, sectionName: string): ArrayBuffer[] {
		moduleNative(module);
		return [...(module.#sections.get(String(sectionName)) ?? [])];
	}

	get [Symbol.toStringTag](): string {
		return "WebAssembly.Module";
	}
}

/** The native `wasm.Module` of a `WebAssembly.Module` argument. */
function moduleNative(module: unknown): Dynamic {
	if (!(module instanceof Module)) throw new TypeError("WebAssembly: the argument must be a WebAssembly.Module");
	return module[kNative];
}

/** The JS function of an exported native function, converting values by its signature. */
function exportedFunction(func: Dynamic): Function {
	const params: ValueType[] = [...func.params];
	const results: ValueType[] = [...func.results];
	const v128 = params.includes("v128") || results.includes("v128");
	const call = (...args: unknown[]): unknown => {
		if (v128) throw v128Error("WebAssembly exported function");
		const converted = params.map((type, i) => toWasm(type, args[i]));
		let result: Dynamic;
		try {
			result = func(...converted);
		} catch (error) {
			rethrow(error);
		}
		if (results.length === 0) return undefined;
		if (results.length === 1) return fromWasm(results[0], result);
		return [...result].map((value, i) => fromWasm(results[i], value));
	};
	(call as Dynamic)[kNative] = func;
	return call;
}

/** The native import for a JS function: converts arguments and results by the import type. */
function hostFunction(fn: Function, params: ValueType[], results: ValueType[]): Function {
	if (params.includes("v128") || results.includes("v128")) {
		return (): never => {
			throw v128Error("WebAssembly imported function");
		};
	}
	return (...args: Dynamic[]): unknown => {
		const result: Dynamic = fn(...args.map((value, i) => fromWasm(params[i], value)));
		if (results.length === 0) return undefined;
		if (results.length === 1) return toWasm(results[0], result);
		const values = [...result];
		if (values.length !== results.length) throw new TypeError("WebAssembly: wrong number of results");
		return values.map((value, i) => toWasm(results[i], value));
	};
}

/** The native `{module: {name: value}}` mapping of a JS import object for `module`. */
function nativeImports(module: Module, importObject: unknown): Dynamic {
	const native = moduleNative(module);
	const imports = [...native.imports];
	if (imports.length === 0) return null;
	if (importObject === null || typeof importObject !== "object") {
		throw new TypeError("WebAssembly.Instance: the module has imports but no import object was given");
	}
	const types = [...native.import_types];
	const mapping: Record<string, Record<string, unknown>> = {};
	imports.forEach(([from, name, kind]: [string, string, string], i: number) => {
		const namespace = (importObject as Dynamic)[from];
		if (namespace === null || typeof namespace !== "object") {
			throw new TypeError(`WebAssembly.Instance: import module "${from}" is not an object`);
		}
		const value = namespace[name];
		let provided: unknown;
		if (kind === "func") {
			if (typeof value !== "function") throw new LinkError(`import ${from}.${name} must be a function`);
			const [params, results] = types[i];
			provided = value[kNative] ?? hostFunction(value, [...params], [...results]);
		} else {
			provided = typeof value === "object" && value !== null ? value[kNative] : undefined;
			if (provided === undefined && kind === "global" && (typeof value === "number" || typeof value === "bigint")) {
				const type = valueType(types[i]);
				if (type === "v128") throw new LinkError(`import ${from}.${name}: a v128 global cannot be given a ${typeof value}`);
				provided = new wasm.Global(type, toWasm(type, value), false);
			}
			if (provided === undefined) {
				throw new LinkError(`import ${from}.${name} must be a WebAssembly.${kind[0].toUpperCase()}${kind.slice(1)}`);
			}
		}
		(mapping[from] ??= {})[name] = provided;
	});
	return mapping;
}

export class Instance {
	#exports: object;

	constructor(module: Module, importObject?: unknown) {
		const mapping = nativeImports(module, importObject);
		let native: Dynamic;
		try {
			native = moduleNative(module).instantiate(mapping);
		} catch (error) {
			rethrow(error);
		}
		const exports: Record<string, unknown> = {};
		for (const [name, kind] of moduleNative(module).exports) {
			const value = native.exports[name];
			switch (kind) {
				case "func":
					exports[name] = exportedFunction(value);
					break;
				case "memory":
					exports[name] = new Memory(ADOPT, value);
					break;
				case "table":
					exports[name] = new Table(ADOPT, value);
					break;
				default:
					exports[name] = new Global(ADOPT, value);
			}
		}
		this.#exports = Object.freeze(exports);
	}

	get exports(): object {
		return this.#exports;
	}

	get [Symbol.toStringTag](): string {
		return "WebAssembly.Instance";
	}
}

export class Memory {
	readonly [kNative]: Dynamic;

	constructor(descriptor: Dynamic, adopted?: Dynamic) {
		if (descriptor === ADOPT) {
			this[kNative] = adopted;
		} else {
			if (descriptor === null || typeof descriptor !== "object") {
				throw new TypeError("WebAssembly.Memory: the descriptor must be an object");
			}
			if (descriptor.shared) throw new TypeError("WebAssembly.Memory: shared memories are not supported");
			const initial = index(descriptor.initial, "initial");
			const maximum = descriptor.maximum === undefined ? null : index(descriptor.maximum, "maximum");
			if (maximum !== null && maximum < initial) {
				throw new RangeError("WebAssembly.Memory: the maximum is below the initial size");
			}
			try {
				this[kNative] = new wasm.Memory(initial, maximum);
			} catch (error) {
				throw new RangeError(builtins.str(error));
			}
		}
	}

	get buffer(): ArrayBuffer {
		return this[kNative].buffer;
	}

	grow(delta: unknown): number {
		const pages = index(delta, "delta");
		try {
			return this[kNative].grow(pages);
		} catch (error) {
			if (error instanceof builtins.ValueError) throw new RangeError(builtins.str(error));
			throw error;
		}
	}

	get [Symbol.toStringTag](): string {
		return "WebAssembly.Memory";
	}
}

export class Table {
	readonly [kNative]: Dynamic;
	#type: ValueType;

	constructor(descriptor: Dynamic, value?: Dynamic) {
		if (descriptor === ADOPT) {
			this[kNative] = value;
			this.#type = valueType(value.element);
		} else {
			if (descriptor === null || typeof descriptor !== "object") {
				throw new TypeError("WebAssembly.Table: the descriptor must be an object");
			}
			const type = valueType(descriptor.element);
			if (type !== "funcref" && type !== "externref") {
				throw new TypeError("WebAssembly.Table: the element type must be funcref or externref");
			}
			const initial = index(descriptor.initial, "initial");
			const maximum = descriptor.maximum === undefined ? null : index(descriptor.maximum, "maximum");
			if (maximum !== null && maximum < initial) {
				throw new RangeError("WebAssembly.Table: the maximum is below the initial size");
			}
			let native: Dynamic;
			try {
				native = new wasm.Table(type, initial, maximum);
			} catch (error) {
				throw new RangeError(builtins.str(error));
			}
			this[kNative] = native;
			this.#type = type;
			const fill = toWasm(type, value === undefined && type === "funcref" ? null : value);
			if (fill !== null) for (let i = 0; i < initial; i++) native.set(i, fill);
		}
	}

	get length(): number {
		return this[kNative].size;
	}

	get(at: unknown): unknown {
		const i = index(at, "index");
		if (i >= this[kNative].size) throw new RangeError("WebAssembly.Table.get: index out of bounds");
		return this[kNative].get(i);
	}

	set(at: unknown, value?: unknown): void {
		const i = index(at, "index");
		if (i >= this[kNative].size) throw new RangeError("WebAssembly.Table.set: index out of bounds");
		this[kNative].set(i, toWasm(this.#type, value === undefined && this.#type === "funcref" ? null : value));
	}

	grow(delta: unknown, value?: unknown): number {
		const count = index(delta, "delta");
		const init = toWasm(this.#type, value === undefined && this.#type === "funcref" ? null : value);
		try {
			return this[kNative].grow(count, init);
		} catch (error) {
			if (error instanceof builtins.ValueError) throw new RangeError(builtins.str(error));
			throw error;
		}
	}

	get [Symbol.toStringTag](): string {
		return "WebAssembly.Table";
	}
}

export class Global {
	readonly [kNative]: Dynamic;
	#type: ValueType;

	constructor(descriptor: Dynamic, value?: Dynamic) {
		if (descriptor === ADOPT) {
			this[kNative] = value;
			this.#type = valueType(value.type);
		} else {
			if (descriptor === null || typeof descriptor !== "object") {
				throw new TypeError("WebAssembly.Global: the descriptor must be an object");
			}
			const type = valueType(descriptor.value);
			if (type === "v128") throw v128Error("WebAssembly.Global");
			this.#type = type;
			const initial =
				value === undefined ? (type === "i64" ? 0n : type === "funcref" ? null : type === "externref" ? undefined : 0) : value;
			this[kNative] = new wasm.Global(type, toWasm(type, initial), Boolean(descriptor.mutable));
		}
	}

	get value(): unknown {
		if (this.#type === "v128") throw v128Error("WebAssembly.Global");
		return fromWasm(this.#type, this[kNative].value);
	}

	set value(value: unknown) {
		if (this.#type === "v128") throw v128Error("WebAssembly.Global");
		if (!this[kNative].mutable) throw new TypeError("WebAssembly.Global: cannot set the value of an immutable global");
		this[kNative].value = toWasm(this.#type, value);
	}

	valueOf(): unknown {
		return this.value;
	}

	get [Symbol.toStringTag](): string {
		return "WebAssembly.Global";
	}
}

/** `WebAssembly.validate(bytes)`. */
export function validate(bytes: unknown): boolean {
	const source = bufferSource(bytes);
	try {
		new wasm.Module(source);
		return true;
	} catch (error) {
		if (error instanceof wasm.CompileError) return false;
		throw error;
	}
}

/** `WebAssembly.compile(bytes)`: compiled synchronously, settled with the module. */
export async function compile(bytes: unknown): Promise<Module> {
	return new Module(bytes);
}

/** `WebAssembly.instantiate(source, importObject)`: an `Instance` for a `Module`, else `{ module, instance }`. */
export async function instantiate(
	source: unknown,
	importObject?: unknown,
): Promise<Instance | { module: Module; instance: Instance }> {
	if (source instanceof Module) return new Instance(source, importObject);
	const module = new Module(source);
	return { module, instance: new Instance(module, importObject) };
}

const WebAssembly = {
	CompileError,
	LinkError,
	RuntimeError,
	Module,
	Instance,
	Memory,
	Table,
	Global,
	validate,
	compile,
	instantiate,
	[Symbol.toStringTag]: "WebAssembly",
};

export default WebAssembly;
