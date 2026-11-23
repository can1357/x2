// node:util — formatting and inspection (internal:util/inspect), deep equality, and the
// function helpers: `inherits`, `promisify`, `callbackify`, `deprecate`, `debuglog`.

import { uvErrmapGet } from "internal:errors";
import { isDeepStrictEqual } from "internal:util/comparisons";
import {
	colors,
	customInspectSymbol,
	format,
	formatWithOptions,
	functionKind,
	inspect,
	inspectDefaultOptions,
	isError,
	styles,
} from "internal:util/inspect";
import { validateFunction, validateString } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const inspectFunction = inspect as Dynamic;
inspectFunction.custom = customInspectSymbol;
inspectFunction.defaultOptions = inspectDefaultOptions;
inspectFunction.colors = colors;
inspectFunction.styles = styles;

export { format, formatWithOptions, inspect, isDeepStrictEqual };

const kCustomPromisify = Symbol.for("nodejs.util.promisify.custom");

/** `promisify(original)`: a promise-returning form of a function whose callback comes last. */
export function promisify(original: Dynamic): Dynamic {
	validateFunction(original, "original");
	const custom = original[kCustomPromisify];
	if (custom !== undefined) {
		validateFunction(custom, "util.promisify.custom");
		return custom;
	}
	const promisified = function (this: unknown, ...args: Dynamic[]): Promise<Dynamic> {
		const { promise, resolve, reject } = Promise.withResolvers<Dynamic>();
		original.call(this, ...args, (err: unknown, ...values: Dynamic[]) => {
			if (err) reject(err);
			else resolve(values.length > 1 ? values : values[0]);
		});
		return promise;
	};
	(promisified as Dynamic)[kCustomPromisify] = promisified;
	return promisified;
}

promisify.custom = kCustomPromisify;

/** `callbackify(original)`: a callback-last form of an async function. */
export function callbackify(original: Dynamic): Dynamic {
	validateFunction(original, "original");
	return function (this: unknown, ...args: Dynamic[]): void {
		const callback = args.pop();
		validateFunction(callback, "last argument");
		Promise.resolve(original.apply(this, args)).then(
			(value: unknown) => process.nextTick(callback, null, value),
			(reason: unknown) => {
				let err = reason;
				if (!reason) {
					const wrapped: Dynamic = new Error("Promise was rejected with a falsy value");
					wrapped.code = "ERR_FALSY_VALUE_REJECTION";
					wrapped.reason = reason;
					err = wrapped;
				}
				process.nextTick(callback, err);
			},
		);
	};
}

/** `inherits(ctor, superCtor)`: the legacy prototype link. */
export function inherits(ctor: Dynamic, superCtor: Dynamic): void {
	validateFunction(ctor, "ctor");
	validateFunction(superCtor, "superCtor");
	ctor.super_ = superCtor;
	Object.setPrototypeOf(ctor.prototype, superCtor.prototype);
}

const warnedCodes = new Set<string>();

/** `deprecate(fn, message[, code])`: `fn` emitting a `DeprecationWarning` on its first call. */
export function deprecate(fn: Dynamic, message: string, code?: string): Dynamic {
	validateFunction(fn, "fn");
	let warned = false;
	return function (this: unknown, ...args: Dynamic[]): Dynamic {
		if (!warned && !(code !== undefined && warnedCodes.has(code))) {
			warned = true;
			if (code !== undefined) warnedCodes.add(code);
			process.emitWarning(message, "DeprecationWarning", code);
		}
		return fn.apply(this, args);
	};
}

/** `debuglog(section)`: a logger enabled when `NODE_DEBUG` names `section`. */
export function debuglog(section: string): Dynamic {
	validateString(section, "section");
	const name = section.toUpperCase();
	const enabled = String(process.env.NODE_DEBUG ?? "")
		.split(/[\s,]+/)
		.some((entry) => entry !== "" && new RegExp(`^${entry.replace(/[|\\{}()[\]^$+?.]/g, "\\$&").replaceAll("*", ".*")}$`, "i").test(section));
	const logger: Dynamic = (...args: unknown[]): void => {
		if (enabled) process.stderr.write(`${name} ${process.pid}: ${format(...args)}\n`);
	};
	logger.enabled = enabled;
	return logger;
}

export const debug = debuglog;

export function isArray(value: unknown): boolean {
	return Array.isArray(value);
}

/** The libuv error name of errno `err` (a negative number), e.g. `ENOENT`. */
export function getSystemErrorName(err: number): string {
	return uvErrmapGet(-err)[0];
}

/** The libuv message of errno `err` (a negative number). */
export function getSystemErrorMessage(err: number): string {
	return uvErrmapGet(-err)[1];
}

/** Node's ANSI escape pattern (lib/internal/util/inspect.js), built on first use. */
let ansi: RegExp | undefined;

export function stripVTControlCharacters(str: string): string {
	validateString(str, "str");
	ansi ??= new RegExp(
		"[\\u001B\\u009B][[\\]()#;?]*(?:(?:(?:(?:;[-a-zA-Z\\d\\/#&.:=?%@~_]+)*|[a-zA-Z\\d]+(?:;[-a-zA-Z\\d\\/#&.:=?%@~_]*)*)?\\u0007)|(?:(?:\\d{1,4}(?:;\\d{0,4})*)?[\\dA-PR-TZcf-ntqry=><~]))",
		"g",
	);
	return str.replace(ansi, "");
}

export const types = {
	isPromise: (value: unknown): boolean => value instanceof Promise,
	isDate: (value: unknown): boolean => value instanceof Date,
	isRegExp: (value: unknown): boolean => value instanceof RegExp,
	isMap: (value: unknown): boolean => value instanceof Map,
	isSet: (value: unknown): boolean => value instanceof Set,
	isNativeError: (value: unknown): boolean => isError(value),
	isArrayBuffer: (value: unknown): boolean => value instanceof ArrayBuffer,
	isAnyArrayBuffer: (value: unknown): boolean => value instanceof ArrayBuffer,
	isArrayBufferView: (value: unknown): boolean => ArrayBuffer.isView(value),
	isDataView: (value: unknown): boolean => value instanceof DataView,
	isTypedArray: (value: unknown): boolean => ArrayBuffer.isView(value) && !(value instanceof DataView),
	isUint8Array: (value: unknown): boolean => value instanceof Uint8Array,
	isAsyncFunction: (value: unknown): boolean =>
		typeof value === "function" && functionKind(value).startsWith("Async"),
	isGeneratorFunction: (value: unknown): boolean =>
		typeof value === "function" && functionKind(value).endsWith("GeneratorFunction"),
};

export default {
	format,
	formatWithOptions,
	inspect,
	isDeepStrictEqual,
	promisify,
	callbackify,
	inherits,
	deprecate,
	debuglog,
	debug,
	isArray,
	getSystemErrorName,
	getSystemErrorMessage,
	stripVTControlCharacters,
	types,
};
