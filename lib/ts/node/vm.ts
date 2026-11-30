import { compileScript, executeScript } from "internal:vm";
import { codedError, invalidArgType } from "internal:errors";
import { validateString } from "internal:validators";
import { ObjectCreate, StringPrototypeSplit } from "internal:primordials";

interface Compiled {
	vars: string[];
	lexicals: (string | boolean)[]; // alternating name, immutable
	strict: boolean;
}

type Options = string | { filename?: string; timeout?: number };
const uninitialized = Symbol("uninitialized lexical binding");
const host = globalThis;
// Bun's context global exposes language intrinsics and console, not the host's
// timers, process, Bun or module bindings. Only expose intrinsics x2 implements.
const intrinsicNames = StringPrototypeSplit(("undefined NaN Infinity isNaN isFinite escape unescape decodeURI decodeURIComponent encodeURI encodeURIComponent eval globalThis parseInt parseFloat ArrayBuffer EvalError RangeError ReferenceError SyntaxError TypeError URIError AggregateError SuppressedError Proxy Reflect JSON Math Atomics WebAssembly console Int8Array Int16Array Int32Array Uint8Array Uint8ClampedArray Uint16Array Uint32Array Float16Array Float32Array Float64Array BigInt64Array BigUint64Array DataView Date Error Boolean Map Number Set WeakMap WeakSet WeakRef FinalizationRegistry Object Function Array RegExp Iterator SharedArrayBuffer DisposableStack AsyncDisposableStack String Promise BigInt Symbol Intl Temporal ShadowRealm"), " ");

function checkObject(value: unknown, name: string): void {
	if (value === null || (typeof value !== "object" && typeof value !== "function")) throw invalidArgType(name, "object", value);
}

function contextGlobal(sandbox: object, defaults: object, vars: Set<string>): object {
	const global = new Proxy(sandbox, {
		has(target, key) { return Reflect.has(target, key) || Object.hasOwn(defaults, key); },
		get(target, key) {
			if (Reflect.has(target, key)) return Reflect.get(target, key);
			return defaults[key];
		},
		set(target, key, value) {
			if (!Reflect.set(target, key, value)) return false;
			if (key !== "Infinity" && key !== "NaN" && key !== "undefined") defaults[key] = value;
			return true;
		},
		deleteProperty(target, key) {
			if (!Reflect.deleteProperty(target, key) || vars.has(key)) return false;
			return Reflect.deleteProperty(defaults, key);
		},
		ownKeys(target) {
			const keys = Reflect.ownKeys(target);
			if (Object.isExtensible(target)) for (const key of Reflect.ownKeys(defaults)) if (!Object.hasOwn(target, key)) keys.push(key);
			return keys;
		},
		getOwnPropertyDescriptor(target, key) {
			const own = Object.getOwnPropertyDescriptor(target, key);
			if (own !== undefined || !Object.isExtensible(target)) return own;
			return Object.getOwnPropertyDescriptor(defaults, key);
		},
	});
	for (const name of intrinsicNames) {
		if (name === "globalThis" || name in host) Object.defineProperty(defaults, name, {
			value: name === "globalThis" ? global : host[name], writable: true, configurable: true, enumerable: false,
		});
	}
	return global;
}

class Environment {
	global: object;
	backing?: object;
	lexicals = new Map<string, { value: unknown; immutable: boolean }>();
	vars = new Set<string>();
	sloppy: object;
	strict: object;
	constructor(sandbox?: object) {
		if (sandbox === undefined) this.global = host;
		else {
			this.backing = Object.create(null);
			this.global = contextGlobal(sandbox, this.backing, this.vars);
		}
		this.sloppy = this.namespace(false);
		this.strict = this.namespace(true);
	}
	namespace(strict: boolean): object {
		const env = this;
		return new Proxy(ObjectCreate(null), {
			get(_, key) {
				const binding = env.lexicals.get(key);
				if (binding !== undefined) {
					if (binding.value === uninitialized) throw new ReferenceError(`Cannot access '${key}' before initialization`);
					return binding.value;
				}
				// Bun keeps a Script's declared var/function binding in the context's
				// own global storage, even when the host changes or deletes its mirror.
				if (env.backing !== undefined && (env.vars.has(key) || key === "Infinity" || key === "NaN" || key === "undefined")) return env.backing[key];
				if (Reflect.has(env.global, key)) return Reflect.get(env.global, key);
				throw new ReferenceError(`${key} is not defined`);
			},
			set(_, key, value) {
				const binding = env.lexicals.get(key);
				if (binding !== undefined) {
					if (binding.immutable && binding.value !== uninitialized) throw new TypeError("Assignment to constant variable.");
					binding.value = value;
				} else {
					if (strict && !Reflect.has(env.global, key)) throw new ReferenceError(`${key} is not defined`);
					if (!Reflect.set(env.global, key, value) && strict) throw new TypeError(`Cannot assign to ${key}`);
				}
				return true;
			},
		});
	}
	run(code: Compiled, options?: Options) {
		if (typeof options === "object" && options !== null && options.timeout !== undefined) {
			throw codedError("ERR_NOT_IMPLEMENTED", "Script execution timeouts are not supported");
		}
		const lex = code.lexicals;
		for (const key of code.vars) if (this.lexicals.has(key)) duplicate(key);
		for (let i = 0; i < lex.length; i += 2) {
			const key = lex[i] as string;
			if (this.lexicals.has(key) || this.vars.has(key) || Object.getOwnPropertyDescriptor(this.global, key)?.configurable === false) duplicate(key);
		}
		for (const key of code.vars) {
			this.vars.add(key);
			if (this.backing !== undefined) {
				if (!Object.hasOwn(this.backing, key)) this.backing[key] = undefined;
			} else if (!Reflect.has(this.global, key)) Reflect.set(this.global, key, undefined);
		}
		for (let i = 0; i < lex.length; i += 2) this.lexicals.set(lex[i] as string, {value: uninitialized, immutable: lex[i + 1] as boolean});
		return executeScript(code, code.strict ? this.strict : this.sloppy, this.global);
	}
}

function duplicate(key: string): never { throw new SyntaxError(`Identifier '${key}' has already been declared`); }
// Bun also contextifies frozen sandboxes: the registry cannot require an own symbol.
const contexts = new WeakMap<object, Environment>();
const current = new Environment();

export function createContext(context: object = {}, options?: object): object {
	checkObject(context, "context");
	if (options !== undefined) {
		checkObject(options, "options");
		if ("codeGeneration" in options || "microtaskMode" in options) {
			throw codedError("ERR_NOT_IMPLEMENTED", "Context code-generation and microtask policies are not supported");
		}
	}
	if (!contexts.has(context)) contexts.set(context, new Environment(context));
	return context;
}
export function isContext(object: object): boolean {
	checkObject(object, "object");
	return contexts.has(object);
}

export class Script {
	#compiled: Compiled;
	constructor(code?: unknown, options?: Options) {
		if (options !== undefined && typeof options !== "string") checkObject(options, "options");
		const filename = typeof options === "string" ? options : options?.filename;
		if (filename !== undefined) validateString(filename, "options.filename");
		this.#compiled = compileScript(String(code), filename ?? "evalmachine.<anonymous>");
	}
	runInContext(context: object, options?: Options) {
		if (!isContext(context)) throw codedError("ERR_INVALID_ARG_TYPE", 'The "contextifiedObject" argument must be an vm.Context', TypeError);
		return contexts.get(context)!.run(this.#compiled, options);
	}
	runInNewContext(context: object = {}, options?: Options) {
		checkObject(context, "context");
		return new Environment(context).run(this.#compiled, options);
	}
	runInThisContext(options?: Options) { return current.run(this.#compiled, options); }
}
export function createScript(code?: unknown, options?: Options) { return new Script(code, options); }
export function runInContext(code: unknown, context: object, options?: Options) { return new Script(code, options).runInContext(context, options); }
export function runInNewContext(code: unknown, context: object = {}, options?: Options) {
	// The module function contextifies the object; unlike runInContext it runs the
	// script in a fresh lexical environment even when context was already contextified.
	createContext(context);
	return new Script(code, options).runInNewContext(context, options);
}
export function runInThisContext(code: unknown, options?: Options) { return new Script(code, options).runInThisContext(options); }
export default { Script, createScript, createContext, isContext, runInContext, runInNewContext, runInThisContext };
