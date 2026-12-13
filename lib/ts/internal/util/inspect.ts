// internal:util/inspect — Node's `util.inspect` formatting algorithm for x2's JS values.
//
// Ported from Node.js lib/internal/util/inspect.js (formatValue, formatRaw,
// formatPrimitive, strEscape, reduceToSingleString, groupArrayElements,
// formatError, improveStack, getStringWidth).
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
// x2 value model (what this port classifies on):
// - plain objects are Python dicts, arrays are Python lists, class instances are
//   instances of the TS class (a Python type), `Map`/`Set`/`RegExp`/`Error` are the
//   runtime's JS types; Python exceptions are `instanceof Error`.
// - Python values with no JS object model ({@link isForeignPython}: modules, tuples,
//   bytes, objects without a `__dict__` of no runtime JS type) print as
//   `[Python <type>: <repr>]`.
// - Node's V8 internals have natives: `previewEntries` (Map/Set iterators) and
//   `promiseDetails` (`internal:types`); weak collections cannot be previewed, so they
//   print `<items unknown>` even under `showHidden`.
// - Without stack traces an error prints as Node prints a frameless error:
//   `[TypeError: msg]`.
// - `inspect.custom` and symbol keys need the runtime's `Symbol`; when the global is
//   absent, custom inspection is unavailable and objects have no symbol keys.

import * as builtins from "py:builtins";
import * as icu from "internal:icu";
import { format, formatWithOptions, inspectPlain } from "internal:node/util";
import {
	boxedPrimitiveValue, isDate, isForeignPython, isModuleNamespaceObject, isNativeError as isError, isPlainObject,
	isTypedArray, isWeakMap, isWeakSet, previewEntries, promiseDetails,
} from "internal:types";
export { isError, isForeignPython };
import {
	isAnyArrayBuffer,
	isArrayBuffer,
	isDataView,
	isGeneratorObject,
	isMapIterator,
	isPromise,
	isSetIterator,
} from "node:util/types";
import { ObjectDefineProperty, SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export interface InspectOptions {
	showHidden?: boolean;
	depth?: number | null;
	colors?: boolean;
	customInspect?: boolean;
	showProxy?: boolean;
	maxArrayLength?: number | null;
	maxStringLength?: number | null;
	breakLength?: number;
	compact?: boolean | number;
	sorted?: boolean | ((a: string, b: string) => number);
	getters?: boolean | "get" | "set";
	numericSeparator?: boolean;
}

const SymbolCtor: Dynamic = typeof (globalThis as Dynamic).Symbol === "function" ? (globalThis as Dynamic).Symbol : undefined;

/** `Symbol.for("nodejs.util.inspect.custom")`, or `undefined` while the runtime has no Symbol. */
export const customInspectSymbol: Dynamic = SymbolCtor === undefined ? undefined : SymbolFor("nodejs.util.inspect.custom");

export const inspectDefaultOptions: InspectOptions = {
	showHidden: false,
	depth: 2,
	colors: false,
	customInspect: true,
	showProxy: false,
	maxArrayLength: 100,
	maxStringLength: 10000,
	breakLength: 80,
	compact: 3,
	sorted: false,
	getters: false,
	numericSeparator: false,
};

const kObjectType = 0;
const kArrayType = 1;
const kArrayExtrasType = 2;
const kMinLineLength = 16;

const keyStrRegExp = /^[a-zA-Z_][a-zA-Z_0-9]*$/;
const strEscapeTest = /[\x00-\x1f\x27\x5c\x7f-\x9f\ud800-\udfff]/;
const strEscapeTestSingle = /[\x00-\x1f\x5c\x7f-\x9f\ud800-\udfff]/;
const colorRegExp = /\u001b\[\d\d?m/g;

const meta = [
	"\\x00", "\\x01", "\\x02", "\\x03", "\\x04", "\\x05", "\\x06", "\\x07",
	"\\b", "\\t", "\\n", "\\x0B", "\\f", "\\r", "\\x0E", "\\x0F",
	"\\x10", "\\x11", "\\x12", "\\x13", "\\x14", "\\x15", "\\x16", "\\x17",
	"\\x18", "\\x19", "\\x1A", "\\x1B", "\\x1C", "\\x1D", "\\x1E", "\\x1F",
	"", "", "", "", "", "", "", "\\'", "", "", "", "", "", "", "", "",
	"", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "",
	"", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "",
	"", "", "", "", "", "", "", "", "", "", "", "", "\\\\", "", "", "",
	"", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "",
	"", "", "", "", "", "", "", "", "", "", "", "", "", "", "", "\\x7F",
	"\\x80", "\\x81", "\\x82", "\\x83", "\\x84", "\\x85", "\\x86", "\\x87",
	"\\x88", "\\x89", "\\x8A", "\\x8B", "\\x8C", "\\x8D", "\\x8E", "\\x8F",
	"\\x90", "\\x91", "\\x92", "\\x93", "\\x94", "\\x95", "\\x96", "\\x97",
	"\\x98", "\\x99", "\\x9A", "\\x9B", "\\x9C", "\\x9D", "\\x9E", "\\x9F",
];

/** ANSI SGR codes `[open, close]` (`util.inspect.colors`). */
export const colors: { [name: string]: number[] } = {
	reset: [0, 0],
	bold: [1, 22],
	dim: [2, 22],
	italic: [3, 23],
	underline: [4, 24],
	blink: [5, 25],
	inverse: [7, 27],
	hidden: [8, 28],
	strikethrough: [9, 29],
	doubleunderline: [21, 24],
	black: [30, 39],
	red: [31, 39],
	green: [32, 39],
	yellow: [33, 39],
	blue: [34, 39],
	magenta: [35, 39],
	cyan: [36, 39],
	white: [37, 39],
	bgBlack: [40, 49],
	bgRed: [41, 49],
	bgGreen: [42, 49],
	bgYellow: [43, 49],
	bgBlue: [44, 49],
	bgMagenta: [45, 49],
	bgCyan: [46, 49],
	bgWhite: [47, 49],
	framed: [51, 54],
	overlined: [53, 55],
	gray: [90, 39],
	redBright: [91, 39],
	greenBright: [92, 39],
	yellowBright: [93, 39],
	blueBright: [94, 39],
	magentaBright: [95, 39],
	cyanBright: [96, 39],
	whiteBright: [97, 39],
	bgGray: [100, 49],
	bgRedBright: [101, 49],
	bgGreenBright: [102, 49],
	bgYellowBright: [103, 49],
	bgBlueBright: [104, 49],
	bgMagentaBright: [105, 49],
	bgCyanBright: [106, 49],
	bgWhiteBright: [107, 49],
};

// Node's aliases: own, non-enumerable entries listed after the canonical names.
const colorAliases: readonly (readonly [string, string])[] = [
	["grey", "gray"],
	["blackBright", "gray"],
	["bgGrey", "bgGray"],
	["bgBlackBright", "bgGray"],
	["faint", "dim"],
	["crossedout", "strikethrough"],
	["strikeThrough", "strikethrough"],
	["crossedOut", "strikethrough"],
	["conceal", "hidden"],
	["swapColors", "inverse"],
	["swapcolors", "inverse"],
	["doubleUnderline", "doubleunderline"],
];
for (let i = 0; i < colorAliases.length; i++) {
	const alias = colorAliases[i][0];
	ObjectDefineProperty(colors, alias, { value: colors[colorAliases[i][1]], writable: true, configurable: true, enumerable: false });
}

/** Style name per value kind (`util.inspect.styles`). */
export const styles: { [kind: string]: string } = {
	special: "cyan",
	number: "yellow",
	bigint: "yellow",
	boolean: "yellow",
	undefined: "grey",
	null: "bold",
	string: "green",
	symbol: "green",
	date: "magenta",
	regexp: "red",
	module: "underline",
};

interface Context {
	showHidden: boolean;
	depth: number;
	colors: boolean;
	customInspect: boolean;
	maxArrayLength: number;
	maxStringLength: number;
	breakLength: number;
	compact: boolean | number;
	sorted: boolean | ((a: string, b: string) => number);
	getters: boolean | "get" | "set";
	numericSeparator: boolean;
	seen: Dynamic[];
	circularValues: Dynamic[];
	circularIndexes: number[];
	indentationLvl: number;
	currentDepth: number;
	budget: { [lvl: string]: number };
	userOptions: Dynamic;
	stylize: (str: string, styleType: string) => string;
}

function stylizeWithColor(str: string, styleType: string): string {
	const style = styles[styleType];
	if (style !== undefined) {
		const color = colors[style];
		if (color !== undefined) return `\u001b[${color[0]}m${str}\u001b[${color[1]}m`;
	}
	return str;
}

function stylizeNoColor(str: string, _styleType: string): string {
	return str;
}

const ModuleType: Dynamic = builtins.type(builtins);
const PyType: Dynamic = builtins.type;

function pyTypeName(value: unknown): string {
	return String(builtins.type(value).__name__);
}

/** Python-level `repr`, bounded by `maxStringLength`. */
function pyRepr(value: unknown, max: number): string {
	let text = String(builtins.repr(value));
	if (text.length > max) text = `${text.slice(0, max)}...`;
	return text;
}

/** A class a program made; builtin constructors (`Map`, `Function`) inspect as functions. */
function isClass(value: unknown): boolean {
	return builtins.isinstance(value, PyType) && Function.prototype.toString.call(value).startsWith("class");
}

/** `[Python <type>: <repr>]` for an {@link isForeignPython} value, the repr cut at `maxLength`. */
export function formatForeignPython(value: unknown, maxLength = Infinity): string {
	const type = builtins.isinstance(value, ModuleType) ? "module" : pyTypeName(value);
	return `[Python ${type}: ${pyRepr(value, maxLength)}]`;
}

function functionName(value: Dynamic): string {
	const name = value.name;
	if (typeof name === "string") return name;
	const pyName = builtins.getattr(value, "__name__", null);
	return typeof pyName === "string" ? pyName : "";
}

const CO_GENERATOR = 0x20;
const CO_COROUTINE = 0x80;
const CO_ASYNC_GENERATOR = 0x200;

function codeFlags(value: unknown): number {
	const code = builtins.getattr(value, "__code__", null);
	if (code === null) return 0;
	const flags = builtins.getattr(code, "co_flags", 0);
	return typeof flags === "number" ? flags : 0;
}

/** `Function`, `AsyncFunction`, `GeneratorFunction` or `AsyncGeneratorFunction`. */
export function functionKind(value: unknown): string {
	const flags = codeFlags(value);
	if ((flags & CO_ASYNC_GENERATOR) !== 0) return "AsyncGeneratorFunction";
	if ((flags & CO_COROUTINE) !== 0) return "AsyncFunction";
	if ((flags & CO_GENERATOR) !== 0) return "GeneratorFunction";
	return "Function";
}

/**
 * The constructor name Node would report for `value`, or `null` for a
 * null-prototype object. Plain objects look up the prototype chain for an own
 * `constructor` function and default to `Object` when the chain reaches
 * `Object.prototype`.
 */
export function getConstructorName(value: Dynamic, boxed = false): string | null {
	if (value === null || value === undefined) return null;
	if (Array.isArray(value)) return "Array";
	if (typeof value === "function") return isClass(value) ? "Function" : functionKind(value);
	if (isPlainObject(value)) {
		let proto: Dynamic = Object.getPrototypeOf(value);
		while (proto !== null && proto !== undefined) {
			if (proto === Object.prototype) return "Object";
			if (isPlainObject(proto)) {
				if (Object.hasOwn(proto, "constructor") && typeof proto.constructor === "function") {
					return functionName(proto.constructor) || "Object";
				}
				proto = Object.getPrototypeOf(proto);
			} else {
				return isClass(proto) ? String(proto.__name__) : "Object";
			}
		}
		return null;
	}
	// The runtime's JS types (module `js`) and generators: the first own `constructor` on the
	// prototype chain that `value` is an instance of, as Node looks it up (`Object` for
	// iterators and generators); other values name their Python type.
	if (boxed || builtins.type(value).__module__ === "js" || isGeneratorObject(value)) {
		for (let proto = value; proto !== null && proto !== undefined; proto = Object.getPrototypeOf(proto)) {
			const ctor = Object.getOwnPropertyDescriptor(proto, "constructor")?.value;
			if (typeof ctor === "function" && ctor.name !== "" && isInstance(value, ctor)) return String(ctor.name);
		}
	}
	return pyTypeName(value);
}

/** `value instanceof ctor`, `false` where `instanceof` throws. */
function isInstance(value: unknown, ctor: Dynamic): boolean {
	try {
		return value instanceof ctor;
	} catch {
		return false;
	}
}

function getUserOptions(ctx: Context): Dynamic {
	const ret: Dynamic = {
		stylize: ctx.stylize,
		showHidden: ctx.showHidden,
		depth: ctx.depth,
		colors: ctx.colors,
		customInspect: ctx.customInspect,
		maxArrayLength: ctx.maxArrayLength,
		maxStringLength: ctx.maxStringLength,
		breakLength: ctx.breakLength,
		compact: ctx.compact,
		sorted: ctx.sorted,
		getters: ctx.getters,
		numericSeparator: ctx.numericSeparator,
	};
	const user = ctx.userOptions;
	if (user !== undefined && user !== null) {
		for (const key in user) {
			if (!(key in ret)) ret[key] = user[key];
		}
	}
	return ret;
}

/**
 * Returns a string representation of `value` (Node's `util.inspect`).
 * Legacy form `inspect(value, showHidden, depth, colors)` is accepted: as in Node, a defined
 * `depth` or `colors` applies first, then `opts` (`showHidden` when a boolean, else the
 * options' own keys). The defaulted parameters keep `inspect.length` at 2.
 */
export function inspect(value: unknown, opts?: Dynamic, depth: Dynamic = undefined, colors: Dynamic = undefined): string {
	// Plain data formats natively under the options the native formatter implements.
	if (depth === undefined && colors === undefined && typeof opts !== "boolean") {
		const text = inspectPlain(value, opts, inspectDefaultOptions, customInspectSymbol);
		if (text !== undefined) return text;
	}
	const ctx: Context = {
		showHidden: inspectDefaultOptions.showHidden as boolean,
		depth: inspectDefaultOptions.depth as number,
		colors: inspectDefaultOptions.colors as boolean,
		customInspect: inspectDefaultOptions.customInspect as boolean,
		maxArrayLength: inspectDefaultOptions.maxArrayLength as number,
		maxStringLength: inspectDefaultOptions.maxStringLength as number,
		breakLength: inspectDefaultOptions.breakLength as number,
		compact: inspectDefaultOptions.compact as boolean | number,
		sorted: inspectDefaultOptions.sorted as boolean,
		getters: inspectDefaultOptions.getters as boolean,
		numericSeparator: inspectDefaultOptions.numericSeparator as boolean,
		seen: [],
		circularValues: [],
		circularIndexes: [],
		indentationLvl: 0,
		currentDepth: 0,
		budget: {},
		userOptions: undefined,
		stylize: stylizeNoColor,
	};
	if (depth !== undefined) ctx.depth = depth;
	if (colors !== undefined) ctx.colors = colors;
	if (typeof opts === "boolean") {
		ctx.showHidden = opts;
	} else if (opts !== undefined && opts !== null && typeof opts === "object") {
		ctx.userOptions = opts;
		for (const key in opts) {
			// Node reads the options' own keys only.
			if (!Object.hasOwn(opts, key)) continue;
			const v = opts[key];
			if (key === "showHidden") ctx.showHidden = v;
			else if (key === "depth") ctx.depth = v;
			else if (key === "colors") ctx.colors = v;
			else if (key === "customInspect") ctx.customInspect = v;
			else if (key === "maxArrayLength") ctx.maxArrayLength = v;
			else if (key === "maxStringLength") ctx.maxStringLength = v;
			else if (key === "breakLength") ctx.breakLength = v;
			else if (key === "compact") ctx.compact = v;
			else if (key === "sorted") ctx.sorted = v;
			else if (key === "getters") ctx.getters = v;
			else if (key === "numericSeparator") ctx.numericSeparator = v;
			else if (key === "stylize" && typeof v === "function") ctx.stylize = v;
		}
	}
	if (ctx.colors) ctx.stylize = stylizeWithColor;
	if (ctx.depth === null) ctx.depth = Infinity;
	if (ctx.maxArrayLength === null) ctx.maxArrayLength = Infinity;
	if (ctx.maxStringLength === null) ctx.maxStringLength = Infinity;
	return formatValue(ctx, value, 0);
}
inspect.custom = customInspectSymbol;
inspect.defaultOptions = inspectDefaultOptions;
inspect.colors = colors;
inspect.styles = styles;

function formatValue(ctx: Context, value: Dynamic, recurseTimes: number, typedArray?: boolean): string {
	if (typeof value !== "object" && typeof value !== "function") {
		return formatPrimitive(ctx.stylize, value, ctx);
	}
	if (value === null) return ctx.stylize("null", "null");

	if (ctx.customInspect && customInspectSymbol !== undefined && !isForeignPython(value)) {
		let maybeCustom: Dynamic;
		try {
			maybeCustom = value[customInspectSymbol];
		} catch {
			maybeCustom = undefined;
		}
		if (typeof maybeCustom === "function" && maybeCustom !== inspect) {
			const depth = ctx.depth - recurseTimes;
			const ret = maybeCustom.call(value, depth, getUserOptions(ctx), inspect);
			if (ret !== value) {
				if (typeof ret !== "string") return formatValue(ctx, ret, recurseTimes);
				return ret.replaceAll("\n", `\n${" ".repeat(ctx.indentationLvl)}`);
			}
		}
	}

	if (ctx.seen.includes(value)) {
		let index = 1;
		const at = ctx.circularValues.indexOf(value);
		if (at === -1) {
			index = ctx.circularValues.length + 1;
			ctx.circularValues.push(value);
			ctx.circularIndexes.push(index);
		} else {
			index = ctx.circularIndexes[at];
		}
		return ctx.stylize(`[Circular *${index}]`, "special");
	}
	return formatRaw(ctx, value, recurseTimes, typedArray);
}

function getKeys(value: Dynamic, ctx: Context): string[] {
	// `showHidden` adds the non-enumerable own properties.
	const keys = ctx.showHidden ? Object.getOwnPropertyNames(value) : Object.keys(value);
	if (isPlainObject(value)) return keys;
	// TS private fields (`#x`) are stored as instance attributes; they are never public keys.
	return keys.filter((k: string) => !k.startsWith("#") && !k.startsWith("__"));
}

/** A canonical array index (`0` … `2 ** 32 - 2`). */
function isArrayIndex(key: string): boolean {
	return /^(?:0|[1-9][0-9]*)$/.test(key) && Number(key) < 2 ** 32 - 1;
}

function getPrefix(constructor: string | null, tag: string, fallback: string, size = ""): string {
	if (constructor === null) {
		if (tag !== "" && fallback !== tag) return `[${fallback}${size}: null prototype] [${tag}] `;
		return `[${fallback}${size}: null prototype] `;
	}
	let result = `${constructor}${size} `;
	if (tag !== "") {
		const position = constructor.indexOf(tag);
		if (position === -1) {
			result += `[${tag}] `;
		} else {
			const endPos = position + tag.length;
			if (endPos !== constructor.length && constructor[endPos] === constructor[endPos].toLowerCase()) {
				result += `[${tag}] `;
			}
		}
	}
	return result;
}

function getCtxStyle(constructor: string | null, tag: string): string {
	return getPrefix(constructor, tag, constructor === null ? "Object" : "");
}

function getClassBase(value: Dynamic, constructor: string | null, tag: string): string {
	const name = String(value.__name__ ?? "") || "(anonymous)";
	let base = `class ${name}`;
	if (constructor !== "Function" && constructor !== null) base += ` [${constructor}]`;
	if (tag !== "" && constructor !== tag) base += ` [${tag}]`;
	const bases = value.__bases__;
	if (bases !== undefined && bases !== null && builtins.len(bases) > 0) {
		const superClass = bases[0];
		if (superClass !== builtins.object) {
			const superName = String(superClass.__name__ ?? "");
			if (superName) base += ` extends ${superName}`;
		}
	}
	return `[${base}]`;
}

function getFunctionBase(ctx: Context, value: Dynamic, constructor: string | null, tag: string): string {
	if (isClass(value)) return getClassBase(value, constructor, tag);
	const type = functionKind(value);
	let base = `[${type}`;
	if (constructor === null) base += " (null prototype)";
	const name = functionName(value);
	if (name === "") base += " (anonymous)";
	else base += `: ${name}`;
	base += "]";
	if (constructor !== type && constructor !== null) base += ` ${constructor}`;
	if (tag !== "" && constructor !== tag) base += ` [${tag}]`;
	return base;
}

function errorHeader(err: Dynamic): string {
	if (err instanceof Error) {
		const toString = err.toString;
		if (typeof toString === "function") return String(err.toString());
	}
	let name = err.name;
	if (typeof name !== "string") name = pyTypeName(err);
	let message = err.message;
	if (typeof message !== "string") message = String(builtins.str(err));
	if (name === "") return message;
	if (message === "") return name;
	return `${name}: ${message}`;
}

function improveStack(stack: string, constructor: string | null, name: string, tag: string): string {
	let len = name.length;
	if (
		constructor === null ||
		(name.endsWith("Error") && stack.startsWith(name) && (stack.length === len || stack[len] === ":" || stack[len] === "\n"))
	) {
		let fallback = "Error";
		if (constructor === null) {
			const start = /^([A-Z][a-z_ A-Z0-9[\]()-]+)(?::|\n {4}at)/.exec(stack) || /^([a-z_A-Z0-9-]*Error)$/.exec(stack);
			fallback = (start && start[1]) || "";
			len = fallback.length;
			fallback = fallback || "Error";
		}
		const prefix = getPrefix(constructor, tag, fallback).slice(0, -1);
		if (name !== prefix) {
			if (prefix.includes(name)) {
				if (len === 0) stack = `${prefix}: ${stack}`;
				else stack = `${prefix}${stack.slice(len)}`;
			} else {
				stack = `${prefix} [${name}]${stack.slice(len)}`;
			}
		}
	}
	return stack;
}

function formatError(err: Dynamic, constructor: string | null, tag: string, ctx: Context, keys: string[]): string {
	let stack = typeof err.stack === "string" && err.stack !== "" ? err.stack : errorHeader(err);
	const message = err.message;
	let name = err.name;
	if (!ctx.showHidden && keys.length !== 0) {
		const stackAt = keys.indexOf("stack");
		if (stackAt !== -1) keys.splice(stackAt, 1);
		const messageAt = keys.indexOf("message");
		if (messageAt !== -1 && (typeof message !== "string" || stack.includes(message))) keys.splice(messageAt, 1);
		const nameAt = keys.indexOf("name");
		if (nameAt !== -1 && (typeof name !== "string" || stack.includes(name))) keys.splice(nameAt, 1);
	}
	// Python exceptions keep their positional `args` as an attribute.
	const argsAt = keys.indexOf("args");
	if (argsAt !== -1 && !(err instanceof Error)) keys.splice(argsAt, 1);
	if (typeof name !== "string") name = err instanceof Error ? "Error" : pyTypeName(err);
	if (Object.hasOwn(err, "cause") && (keys.length === 0 || !keys.includes("cause"))) keys.push("cause");
	const errors = err.errors;
	if (Array.isArray(errors) && Object.hasOwn(err, "errors") && (keys.length === 0 || !keys.includes("errors"))) keys.push("errors");

	stack = improveStack(stack, constructor, name, tag);
	let pos = (typeof message === "string" && message !== "" && stack.indexOf(message)) || -1;
	if (pos !== -1) pos += message.length;
	const stackStart = stack.indexOf("\n    at", pos);
	if (stackStart === -1) {
		stack = `[${stack}]`;
	} else if (ctx.colors) {
		stack = `${stack.slice(0, stackStart)}${ctx.stylize(stack.slice(stackStart), "undefined")}`;
	}
	if (ctx.indentationLvl !== 0) {
		const indentation = " ".repeat(ctx.indentationLvl);
		stack = stack.replaceAll("\n", `\n${indentation}`);
	}
	return stack;
}

/** A module namespace object, as Node shows it: `[Module: null prototype] { a: 1 }`, with
 * `<uninitialized>` for a binding whose declaration has not run. */
function formatNamespace(ctx: Context, value: Dynamic, recurseTimes: number): string {
	const prefix = "[Module: null prototype]";
	if (recurseTimes > ctx.depth) return ctx.stylize(prefix, "special");
	const names = Reflect.ownKeys(value).filter((key): key is string => typeof key === "string");
	if (names.length === 0) return `${prefix} {}`;
	ctx.seen.push(value);
	const output: string[] = [];
	for (const name of names) {
		let shown: string;
		ctx.indentationLvl += 2;
		try {
			shown = formatValue(ctx, value[name], recurseTimes + 1);
		} catch {
			shown = ctx.stylize("<uninitialized>", "special");
		} finally {
			ctx.indentationLvl -= 2;
		}
		const key = keyStrRegExp.test(name) ? ctx.stylize(name, "name") : ctx.stylize(strEscape(name), "string");
		output.push(`${key}: ${shown}`);
	}
	ctx.seen.pop();
	return reduceToSingleString(ctx, output, "", [`${prefix} {`, "}"], kObjectType, recurseTimes + 1, value);
}

function formatRaw(ctx: Context, value: Dynamic, recurseTimes: number, typedArray?: boolean): string {
	let keys: string[] = [];
	let symbols: symbol[] | undefined;
	let base = "";
	let formatter: (ctx: Context, value: Dynamic, recurseTimes: number) => string[] = getEmptyFormatArray;
	let braces: string[] = ["{", "}"];
	let extrasType = kObjectType;
	let extraKeys: string[] | undefined;

	if (isModuleNamespaceObject(value)) return formatNamespace(ctx, value, recurseTimes);
	if (isForeignPython(value)) return ctx.stylize(formatForeignPython(value, ctx.maxStringLength), "special");

	const boxed = boxedPrimitiveValue(value);
	const constructor = boxed !== undefined && Object.getPrototypeOf(value) === null ? null : getConstructorName(value, boxed !== undefined);
	const tag = getTag(ctx, value);

	if (boxed !== undefined && constructor !== "Object") {
		const type = typeof boxed;
		const kind = type === "bigint" ? "BigInt" : type[0].toUpperCase() + type.slice(1);
		let label = kind;
		if (constructor !== kind) label += ` (${constructor ?? "null prototype"})`;
		keys = ctx.showHidden ? Object.getOwnPropertyNames(value) : Object.keys(value);
		// The string's virtual indexed characters are already in the displayed payload.
		if (type === "string") keys = keys.filter((key) => !isArrayIndex(key) || Number(key) >= boxed.length);
		symbols = Object.getOwnPropertySymbols(value).filter(
			(key) => ctx.showHidden || Object.prototype.propertyIsEnumerable.call(value, key),
		);
		base = ctx.stylize(`[${label}: ${formatPrimitive((text) => text, boxed, ctx)}]`, type);
		if (tag !== "" && tag !== kind && tag !== constructor) base += ` [${tag}]`;
		if (keys.length === 0 && symbols.length === 0) return base;
	} else if (Array.isArray(value)) {
		const prefix = constructor !== "Array" ? getPrefix(constructor, tag, "Array", `(${value.length})`) : "";
		braces = [`${prefix}[`, "]"];
		keys = getKeys(value, ctx).filter((key) => !isArrayIndex(key));
		if (value.length === 0 && keys.length === 0) return `${braces[0]}]`;
		extrasType = kArrayExtrasType;
		formatter = formatArray;
	} else if (value instanceof Set) {
		const size = value.size;
		const prefix = getPrefix(constructor, tag, "Set", `(${size})`);
		keys = getKeys(value, ctx);
		formatter = formatSet;
		if (size === 0 && keys.length === 0) return `${prefix}{}`;
		braces = [`${prefix}{`, "}"];
	} else if (value instanceof Map) {
		const size = value.size;
		const prefix = getPrefix(constructor, tag, "Map", `(${size})`);
		keys = getKeys(value, ctx);
		formatter = formatMap;
		if (size === 0 && keys.length === 0) return `${prefix}{}`;
		braces = [`${prefix}{`, "}"];
	} else if (isTypedArray(value)) {
		const size = value.length;
		const prefix = getPrefix(constructor, tag, "", `(${size})`);
		braces = [`${prefix}[`, "]"];
		if (size === 0) return `${braces[0]}]`;
		formatter = formatTypedArray;
		extrasType = kArrayExtrasType;
	} else if (isMapIterator(value) || isSetIterator(value)) {
		keys = getKeys(value, ctx);
		const iteratorBraces = getIteratorBraces(isMapIterator(value) ? "Map" : "Set", tag);
		braces = iteratorBraces;
		formatter = (ctx, value, recurseTimes) => formatIterator(iteratorBraces, ctx, value, recurseTimes);
	} else {
		keys = getKeys(value, ctx);
		braces = ["{", "}"];
		if (typeof value === "function") {
			base = getFunctionBase(ctx, value, constructor, tag);
			if (keys.length === 0) return ctx.stylize(base, "special");
		} else if (constructor === "Object") {
			if (tag !== "") braces[0] = `${getPrefix(constructor, tag, "Object")}{`;
			if (keys.length === 0) return `${braces[0]}}`;
		} else if (value instanceof RegExp) {
			base = `/${value.source}/${value.flags}`;
			const prefix = getPrefix(constructor, tag, "RegExp");
			if (prefix !== "RegExp ") base = `${prefix}${base}`;
			base = ctx.stylize(base, "regexp");
			if (keys.length === 0 || recurseTimes > ctx.depth) return base;
		} else if (isDate(value)) {
			base = Number.isNaN(value.getTime()) ? value.toString() : value.toISOString();
			const prefix = getPrefix(constructor, tag, "Date");
			if (prefix !== "Date ") base = `${prefix}${base}`;
			if (keys.length === 0) return ctx.stylize(base, "date");
		} else if (isError(value)) {
			base = formatError(value, constructor, tag, ctx, keys);
			if (keys.length === 0) return base;
		} else if (isAnyArrayBuffer(value)) {
			// DataView takes the slow path: its `buffer` is no primitive.
			const prefix = getPrefix(constructor, tag, isArrayBuffer(value) ? "ArrayBuffer" : "SharedArrayBuffer");
			if (typedArray === undefined) {
				formatter = formatArrayBuffer;
			} else if (keys.length === 0) {
				return `${prefix}{ [byteLength]: ${formatNumber(ctx.stylize, value.byteLength, false)} }`;
			}
			braces[0] = `${prefix}{`;
			extraKeys = ["byteLength"];
		} else if (isDataView(value)) {
			braces[0] = `${getPrefix(constructor, tag, "DataView")}{`;
			// `buffer` goes last: it is no primitive like the others.
			extraKeys = ["byteLength", "byteOffset", "buffer"];
		} else if (isPromise(value)) {
			braces[0] = `${getPrefix(constructor, tag, "Promise")}{`;
			formatter = formatPromise;
		} else if (isWeakSet(value)) {
			braces[0] = `${getPrefix(constructor, tag, "WeakSet")}{`;
			formatter = formatWeakCollection;
		} else if (isWeakMap(value)) {
			braces[0] = `${getPrefix(constructor, tag, "WeakMap")}{`;
			formatter = formatWeakCollection;
		} else {
			if (keys.length === 0) return `${getCtxStyle(constructor, tag)}{}`;
			braces[0] = `${getCtxStyle(constructor, tag)}{`;
		}
	}

	if (recurseTimes > ctx.depth) {
		let constructorName = getCtxStyle(constructor, tag).slice(0, -1);
		if (constructor !== null) constructorName = `[${constructorName}]`;
		return ctx.stylize(constructorName, "special");
	}
	recurseTimes += 1;
	ctx.seen.push(value);
	ctx.currentDepth = recurseTimes;
	const output = formatter(ctx, value, recurseTimes);
	for (const key of extraKeys ?? []) {
		let formatted: string;
		try {
			formatted = formatExtraProperty(ctx, value, recurseTimes, key, typedArray);
		} catch {
			// A detached buffer: its view's properties come from the buffer.
			formatted = formatExtraProperty(ctx, { [key]: value.buffer[key] }, recurseTimes, key, typedArray);
		}
		output.push(formatted);
	}
	for (let i = 0; i < keys.length; i++) {
		output.push(formatProperty(ctx, value, recurseTimes, keys[i], extrasType, symbols !== undefined));
	}
	if (symbols !== undefined) for (const symbol of symbols) {
		output.push(formatProperty(ctx, value, recurseTimes, symbol, extrasType, true));
	}
	const circularAt = ctx.circularValues.indexOf(value);
	if (circularAt !== -1) {
		const reference = ctx.stylize(`<ref *${ctx.circularIndexes[circularAt]}>`, "special");
		if (ctx.compact !== true) base = base === "" ? reference : `${reference} ${base}`;
		else braces[0] = `${reference} ${braces[0]}`;
	}
	ctx.seen.pop();

	if (ctx.sorted) {
		const comparator = ctx.sorted === true ? undefined : ctx.sorted;
		if (extrasType === kObjectType) {
			output.sort(comparator);
		} else if (keys.length > 1) {
			const sorted = output.slice(output.length - keys.length).sort(comparator);
			output.splice(output.length - keys.length, keys.length, ...sorted);
		}
	}

	const res = reduceToSingleString(ctx, output, base, braces, extrasType, recurseTimes, value);
	const lvl = String(ctx.indentationLvl);
	const newLength = (ctx.budget[lvl] || 0) + res.length;
	ctx.budget[lvl] = newLength;
	if (newLength > 2 ** 27) ctx.depth = -1;
	return res;
}

function getEmptyFormatArray(_ctx: Context, _value: Dynamic, _recurseTimes: number): string[] {
	return [];
}

function remainingText(remaining: number): string {
	return `... ${remaining} more item${remaining > 1 ? "s" : ""}`;
}

function formatArray(ctx: Context, value: Dynamic[], recurseTimes: number): string[] {
	const valLen = value.length;
	const len = Math.min(Math.max(0, ctx.maxArrayLength), valLen);
	const remaining = valLen - len;
	const output: string[] = [];
	for (let i = 0; i < len; i++) {
		output.push(formatArrayValue(ctx, value[i], recurseTimes));
	}
	if (remaining > 0) output.push(remainingText(remaining));
	return output;
}

function formatArrayValue(ctx: Context, value: Dynamic, recurseTimes: number): string {
	ctx.indentationLvl += 2;
	const str = formatValue(ctx, value, recurseTimes);
	ctx.indentationLvl -= 2;
	return str;
}

function formatTypedArray(ctx: Context, value: Dynamic, _recurseTimes: number): string[] {
	const length = value.length;
	const maxLength = Math.min(Math.max(0, ctx.maxArrayLength), length);
	const remaining = length - maxLength;
	const output: string[] = [];
	for (let i = 0; i < maxLength; ++i) {
		const v = value[i];
		output.push(typeof v === "number" ? formatNumber(ctx.stylize, v, ctx.numericSeparator) : formatBigInt(ctx.stylize, v, ctx.numericSeparator));
	}
	if (remaining > 0) output.push(remainingText(remaining));
	return output;
}

function formatSet(ctx: Context, value: Dynamic, recurseTimes: number): string[] {
	const length = value.size;
	const maxLength = Math.min(Math.max(0, ctx.maxArrayLength), length);
	const remaining = length - maxLength;
	const output: string[] = [];
	ctx.indentationLvl += 2;
	let i = 0;
	for (const v of value) {
		if (i >= maxLength) break;
		output.push(formatValue(ctx, v, recurseTimes));
		i++;
	}
	if (remaining > 0) output.push(remainingText(remaining));
	ctx.indentationLvl -= 2;
	return output;
}

function formatMap(ctx: Context, value: Dynamic, recurseTimes: number): string[] {
	const length = value.size;
	const maxLength = Math.min(Math.max(0, ctx.maxArrayLength), length);
	const remaining = length - maxLength;
	const output: string[] = [];
	ctx.indentationLvl += 2;
	let i = 0;
	for (const entry of value) {
		if (i >= maxLength) break;
		output.push(`${formatValue(ctx, entry[0], recurseTimes)} => ${formatValue(ctx, entry[1], recurseTimes)}`);
		i++;
	}
	if (remaining > 0) output.push(remainingText(remaining));
	ctx.indentationLvl -= 2;
	return output;
}

/**
 * The `Symbol.toStringTag` a prefix shows (`Object [Generator] {}`): `value`'s tag, unless
 * `value` lists it as a property itself (own and enumerable; own under `showHidden`).
 */
function getTag(ctx: Context, value: Dynamic): string {
	if (SymbolCtor === undefined) return "";
	const key = SymbolCtor.toStringTag;
	let tag: unknown;
	try {
		tag = value[key];
	} catch {
		return "";
	}
	if (typeof tag !== "string") return "";
	const listed = ctx.showHidden ? Object.hasOwn(value, key) : Object.prototype.propertyIsEnumerable.call(value, key);
	return tag !== "" && listed ? "" : tag;
}

function getIteratorBraces(type: string, tag: string): string[] {
	if (tag !== `${type} Iterator`) {
		if (tag !== "") tag += "] [";
		tag += `${type} Iterator`;
	}
	return [`[${tag}] {`, "}"];
}

/** A `Map`/`Set` iterator's remaining entries, read without advancing it; an `entries()` iterator's braces say `Entries`. */
function formatIterator(braces: string[], ctx: Context, value: Dynamic, recurseTimes: number): string[] {
	const [entries, isKeyValue] = previewEntries(value);
	if (isKeyValue) {
		braces[0] = braces[0].replace(/ Iterator] \{$/, " Entries] {");
		return formatMapIterInner(ctx, recurseTimes, entries);
	}
	return formatSetIterInner(ctx, recurseTimes, entries);
}

function formatSetIterInner(ctx: Context, recurseTimes: number, entries: Dynamic[]): string[] {
	const maxLength = Math.min(Math.max(ctx.maxArrayLength, 0), entries.length);
	const output: string[] = [];
	ctx.indentationLvl += 2;
	for (let i = 0; i < maxLength; i++) output.push(formatValue(ctx, entries[i], recurseTimes));
	ctx.indentationLvl -= 2;
	const remaining = entries.length - maxLength;
	if (remaining > 0) output.push(remainingText(remaining));
	return output;
}

/** An `entries()` iterator's `[key, value]` pairs, each as `[ key, value ]`. */
function formatMapIterInner(ctx: Context, recurseTimes: number, entries: Dynamic[][]): string[] {
	const maxLength = Math.min(Math.max(ctx.maxArrayLength, 0), entries.length);
	const output: string[] = [];
	ctx.indentationLvl += 2;
	for (let i = 0; i < maxLength; i++) {
		const [key, item] = entries[i];
		const pair = [formatValue(ctx, key, recurseTimes), formatValue(ctx, item, recurseTimes)];
		output.push(reduceToSingleString(ctx, pair, "", ["[", "]"], kArrayExtrasType, recurseTimes, undefined));
	}
	ctx.indentationLvl -= 2;
	const remaining = entries.length - maxLength;
	if (remaining > 0) output.push(remainingText(remaining));
	return output;
}

function formatArrayBuffer(ctx: Context, value: Dynamic): string[] {
	let buffer: Uint8Array;
	try {
		buffer = new Uint8Array(value);
	} catch {
		return [ctx.stylize("(detached)", "special")];
	}
	const shown = buffer.subarray(0, Math.max(0, Math.min(ctx.maxArrayLength, buffer.length)));
	let str = Array.from(shown, (byte) => byte.toString(16).padStart(2, "0")).join(" ");
	const remaining = buffer.length - ctx.maxArrayLength;
	if (remaining > 0) str += ` ... ${remaining} more byte${remaining > 1 ? "s" : ""}`;
	return [`${ctx.stylize("[Uint8Contents]", "special")}: <${str}>`];
}

/** `promiseDetails` states. */
const kPending = 0;
const kRejected = 2;

function formatPromise(ctx: Context, value: Dynamic, recurseTimes: number): string[] {
	const [state, result] = promiseDetails(value);
	if (state === kPending) return [ctx.stylize("<pending>", "special")];
	ctx.indentationLvl += 2;
	const str = formatValue(ctx, result, recurseTimes);
	ctx.indentationLvl -= 2;
	return [state === kRejected ? `${ctx.stylize("<rejected>", "special")} ${str}` : str];
}

function formatWeakCollection(ctx: Context): string[] {
	return [ctx.stylize("<items unknown>", "special")];
}

/** A getter Node lists in brackets: an `ArrayBuffer`'s or `DataView`'s `byteLength`, … */
function formatExtraProperty(ctx: Context, value: Dynamic, recurseTimes: number, key: string, typedArray?: boolean): string {
	ctx.indentationLvl += 2;
	const str = formatValue(ctx, value[key], recurseTimes, typedArray);
	ctx.indentationLvl -= 2;
	return `${ctx.stylize(`[${key}]`, "string")}: ${str}`;
}

function formatProperty(ctx: Context, value: Dynamic, recurseTimes: number, key: Dynamic, type: number, boxed = false): string {
	let name: string;
	let extra = " ";
	const diff = ctx.compact !== true || type !== kObjectType ? 2 : 3;
	ctx.indentationLvl += diff;
	const desc = boxed ? Object.getOwnPropertyDescriptor(value, key) : undefined;
	const str = desc && !("value" in desc)
		? formatAccessor(ctx, value, recurseTimes, desc)
		: formatValue(ctx, desc ? desc.value : value[key], recurseTimes);
	if (diff === 3 && ctx.breakLength < getStringWidth(str, ctx.colors)) {
		extra = `\n${" ".repeat(ctx.indentationLvl)}`;
	}
	ctx.indentationLvl -= diff;
	if (type === kArrayType) return str;
	if (typeof key === "symbol") {
		const shown = ctx.stylize(String(key), "symbol");
		name = Object.prototype.propertyIsEnumerable.call(value, key) ? shown : `[${shown}]`;
	} else if (ctx.showHidden && Object.getOwnPropertyDescriptor(value, key)?.enumerable === false) {
		name = `[${key}]`;
	} else if (keyStrRegExp.test(key)) {
		name = key === "__proto__" ? "['__proto__']" : ctx.stylize(key, "name");
	} else {
		name = ctx.stylize(strEscape(key), "string");
	}
	return `${name}:${extra}${str}`;
}

/** An accessor on a boxed primitive is displayed without calling it unless requested. */
function formatAccessor(ctx: Context, receiver: Dynamic, depth: number, desc: PropertyDescriptor): string {
	const label = desc.get ? (desc.set ? "Getter/Setter" : "Getter") : "Setter";
	if (desc.get && (ctx.getters === true || ctx.getters === (desc.set ? "set" : "get"))) {
		let result: Dynamic;
		try {
			result = desc.get.call(receiver);
		} catch (error) {
			return ctx.stylize(`[${label}: <Inspection threw (${(error as Dynamic)?.message})>]`, "special");
		}
		return `[${ctx.stylize(label, "special")}: ${formatValue(ctx, result, depth)}]`;
	}
	return ctx.stylize(`[${label}]`, "special");
}

function addQuotes(str: string, quotes: number): string {
	if (quotes === -1) return `"${str}"`;
	if (quotes === -2) return `\`${str}\``;
	return `'${str}'`;
}

/** Quotes and escapes `str` exactly as `util.inspect` does. */
export function strEscape(str: string): string {
	let escapeTest = strEscapeTest;
	let singleQuote = 39;
	if (str.includes("'")) {
		if (!str.includes('"')) singleQuote = -1;
		else if (!str.includes("`") && !str.includes("${")) singleQuote = -2;
		if (singleQuote !== 39) escapeTest = strEscapeTestSingle;
	}
	if (!escapeTest.test(str)) return addQuotes(str, singleQuote);
	let result = "";
	let last = 0;
	for (let i = 0; i < str.length; i++) {
		const point = str.charCodeAt(i);
		if (point === singleQuote || point === 92 || point < 32 || (point > 126 && point < 160)) {
			if (last === i) result += meta[point];
			else result += `${str.slice(last, i)}${meta[point]}`;
			last = i + 1;
		} else if (point >= 0xd800 && point <= 0xdfff) {
			if (point <= 0xdbff && i + 1 < str.length) {
				const next = str.charCodeAt(i + 1);
				if (next >= 0xdc00 && next <= 0xdfff) {
					i++;
					continue;
				}
			}
			result += `${str.slice(last, i)}\\u${point.toString(16)}`;
			last = i + 1;
		}
	}
	if (last !== str.length) result += str.slice(last);
	return addQuotes(result, singleQuote);
}

function addNumericSeparator(integerString: string): string {
	let result = "";
	let i = integerString.length;
	const start = integerString.startsWith("-") ? 1 : 0;
	for (; i >= start + 4; i -= 3) result = `_${integerString.slice(i - 3, i)}${result}`;
	return i === integerString.length ? integerString : `${integerString.slice(0, i)}${result}`;
}

function addNumericSeparatorEnd(integerString: string): string {
	let result = "";
	let i = 0;
	for (; i < integerString.length - 3; i += 3) result += `${integerString.slice(i, i + 3)}_`;
	return i === 0 ? integerString : `${result}${integerString.slice(i)}`;
}

function formatNumber(fn: (s: string, t: string) => string, number: number, numericSeparator: boolean): string {
	if (!numericSeparator) {
		if (Object.is(number, -0)) return fn("-0", "number");
		return fn(`${number}`, "number");
	}
	const numberString = String(number);
	const integer = Math.trunc(number);
	if (integer === number) {
		if (!Number.isFinite(number) || numberString.includes("e")) return fn(numberString, "number");
		return fn(addNumericSeparator(numberString), "number");
	}
	if (Number.isNaN(number)) return fn(numberString, "number");
	const decimalIndex = numberString.indexOf(".");
	const integerPart = numberString.slice(0, decimalIndex);
	const fractionalPart = numberString.slice(decimalIndex + 1);
	return fn(`${addNumericSeparator(integerPart)}.${addNumericSeparatorEnd(fractionalPart)}`, "number");
}

function formatBigInt(fn: (s: string, t: string) => string, bigint: Dynamic, numericSeparator: boolean): string {
	const string = String(bigint);
	if (!numericSeparator) return fn(`${string}n`, "bigint");
	return fn(`${addNumericSeparator(string)}n`, "bigint");
}

function formatPrimitive(fn: (s: string, t: string) => string, value: Dynamic, ctx: Context): string {
	if (typeof value === "string") {
		let trailer = "";
		if (value.length > ctx.maxStringLength) {
			const remaining = value.length - ctx.maxStringLength;
			value = value.slice(0, ctx.maxStringLength);
			trailer = `... ${remaining} more character${remaining > 1 ? "s" : ""}`;
		}
		if (ctx.compact !== true && value.length > kMinLineLength && value.length > ctx.breakLength - ctx.indentationLvl - 4) {
			return (
				value
					.split(/(?<=\n)/)
					.map((line: string) => fn(strEscape(line), "string"))
					.join(` +\n${" ".repeat(ctx.indentationLvl + 2)}`) + trailer
			);
		}
		return fn(strEscape(value), "string") + trailer;
	}
	if (typeof value === "number") return formatNumber(fn, value, ctx.numericSeparator);
	if (typeof value === "bigint") return formatBigInt(fn, value, ctx.numericSeparator);
	if (typeof value === "boolean") return fn(`${value}`, "boolean");
	if (typeof value === "undefined") return fn("undefined", "undefined");
	return fn(String(value), "symbol");
}

function removeColors(str: string): string {
	return str.replace(colorRegExp, "");
}

/** Monospace display width (East Asian wide = 2, combining/control = 0). */
export function getStringWidth(str: string, removeControlChars = true): number {
	return icu.displayWidth(str.normalize("NFC"), !removeControlChars, false, true);
}

function groupArrayElements(ctx: Context, output: string[], value: Dynamic): string[] {
	let totalLength = 0;
	let maxLength = 0;
	let i = 0;
	let outputLength = output.length;
	if (ctx.maxArrayLength < output.length) outputLength--;
	const separatorSpace = 2;
	const dataLen: number[] = [];
	for (; i < outputLength; i++) {
		const len = getStringWidth(output[i], ctx.colors) as number;
		dataLen.push(len);
		totalLength += len + separatorSpace;
		if (maxLength < len) maxLength = len;
	}
	const actualMax = maxLength + separatorSpace;
	if (actualMax * 3 + ctx.indentationLvl < ctx.breakLength && (totalLength / actualMax > 5 || maxLength <= 6)) {
		const approxCharHeights = 2.5;
		const averageBias = Math.sqrt(actualMax - totalLength / output.length);
		const biasedMax = Math.max(actualMax - 3 - averageBias, 1);
		const columns = Math.min(
			Math.round(Math.sqrt(approxCharHeights * biasedMax * outputLength) / biasedMax),
			Math.floor((ctx.breakLength - ctx.indentationLvl) / actualMax),
			(ctx.compact as number) * 4,
			15,
		);
		if (columns <= 1) return output;
		const tmp: string[] = [];
		const maxLineLength: number[] = [];
		for (let c = 0; c < columns; c++) {
			let lineMaxLength = 0;
			for (let j = c; j < output.length; j += columns) {
				if (dataLen[j] > lineMaxLength) lineMaxLength = dataLen[j];
			}
			maxLineLength.push(lineMaxLength + separatorSpace);
		}
		let padStart = true;
		if (value !== undefined) {
			for (let k = 0; k < output.length; k++) {
				if (typeof value[k] !== "number" && typeof value[k] !== "bigint") {
					padStart = false;
					break;
				}
			}
		}
		for (let k = 0; k < outputLength; k += columns) {
			const max = Math.min(k + columns, outputLength);
			let str = "";
			let j = k;
			for (; j < max - 1; j++) {
				const padding = maxLineLength[j - k] + output[j].length - dataLen[j];
				str += padStart ? `${output[j]}, `.padStart(padding, " ") : `${output[j]}, `.padEnd(padding, " ");
			}
			if (padStart) {
				const padding = maxLineLength[j - k] + output[j].length - dataLen[j] - separatorSpace;
				str += output[j].padStart(padding, " ");
			} else {
				str += output[j];
			}
			tmp.push(str);
		}
		if (ctx.maxArrayLength < output.length) tmp.push(output[outputLength]);
		output = tmp;
	}
	return output;
}

function isBelowBreakLength(ctx: Context, output: string[], start: number, base: string): boolean {
	let totalLength = output.length + start;
	if (totalLength + output.length > ctx.breakLength) return false;
	for (let i = 0; i < output.length; i++) {
		totalLength += ctx.colors ? removeColors(output[i]).length : output[i].length;
		if (totalLength > ctx.breakLength) return false;
	}
	return base === "" || !base.includes("\n");
}

function reduceToSingleString(
	ctx: Context,
	output: string[],
	base: string,
	braces: string[],
	extrasType: number,
	recurseTimes: number,
	value: Dynamic,
): string {
	if (ctx.compact !== true) {
		if (typeof ctx.compact === "number" && ctx.compact >= 1) {
			const entries = output.length;
			if (extrasType === kArrayExtrasType && entries > 6) output = groupArrayElements(ctx, output, value);
			if (ctx.currentDepth - recurseTimes < ctx.compact && entries === output.length) {
				const start = output.length + ctx.indentationLvl + braces[0].length + base.length + 10;
				if (isBelowBreakLength(ctx, output, start, base)) {
					const joinedOutput = output.join(", ");
					if (!joinedOutput.includes("\n")) {
						return `${base ? `${base} ` : ""}${braces[0]} ${joinedOutput} ${braces[1]}`;
					}
				}
			}
		}
		const indentation = `\n${" ".repeat(ctx.indentationLvl)}`;
		return `${base ? `${base} ` : ""}${braces[0]}${indentation}  ${output.join(`,${indentation}  `)}${indentation}${braces[1]}`;
	}
	if (isBelowBreakLength(ctx, output, 0, base)) {
		return `${braces[0]}${base ? ` ${base}` : ""} ${output.join(", ")} ${braces[1]}`;
	}
	const indentation = " ".repeat(ctx.indentationLvl);
	const ln = base === "" && braces[0].length === 1 ? " " : `${base ? ` ${base}` : ""}\n${indentation}  `;
	return `${braces[0]}${ln}${output.join(`,\n${indentation}  `)} ${braces[1]}`;
}

const operatorContains: Dynamic = builtins.getattr(builtins.__import__("_operator"), "contains");

/**
 * Whether `%s` should inspect `value` rather than call its `toString()`: true unless a
 * user-defined `toString` exists on the object, its prototype chain (plain objects) or
 * its class hierarchy. Classes of the JS runtime (`js.*`) and of library internals
 * (`internal:*`) count as built-in, as Node counts primordial constructors.
 */
function hasBuiltInToString(value: Dynamic): boolean {
	if (Object.hasOwn(value, "toString")) return false;
	if (isPlainObject(value)) {
		let proto: Dynamic = Object.getPrototypeOf(value);
		while (proto !== null && proto !== undefined && proto !== Object.prototype && isPlainObject(proto)) {
			if (Object.hasOwn(proto, "toString")) return false;
			proto = Object.getPrototypeOf(proto);
		}
		return true;
	}
	if (typeof value.toString !== "function") return true;
	for (const klass of builtins.type(value).__mro__) {
		if (operatorContains(klass.__dict__, "toString")) {
			const module = String(klass.__module__);
			return module === "js" || module === "builtins" || module.startsWith("internal:");
		}
	}
	return true;
}

function tryStringify(arg: unknown): string {
	try {
		return JSON.stringify(arg);
	} catch (err) {
		const message = String((err as Dynamic).message ?? "");
		if (/circular/i.test(message)) return "[Circular]";
		throw err;
	}
}

/**
 * `util.format(...args)` (printf-like `%s %d %i %f %j %o %O %c %%`, remaining arguments
 * inspected) and `util.formatWithOptions(inspectOptions, ...args)` are natives
 * (internal:node/util) that format plain data themselves and call
 * {@link formatWithOptionsInternal} for the rest.
 */
export { format, formatWithOptions };

/** Node's `formatWithOptionsInternal`: `util.formatWithOptions(inspectOptions, ...args)`. */
export function formatWithOptionsInternal(inspectOptions: Dynamic, args: Dynamic[]): string {
	const first = args[0];
	const numericSeparator = inspectOptions?.numericSeparator ?? inspectDefaultOptions.numericSeparator;
	let a = 0;
	let str = "";
	let join = "";
	if (typeof first === "string") {
		if (args.length === 1) return first;
		let tempStr = "";
		let lastPos = 0;
		for (let i = 0; i < first.length - 1; i++) {
			if (first.charCodeAt(i) === 37) {
				const nextChar = first.charCodeAt(++i);
				if (a + 1 !== args.length) {
					switch (nextChar) {
						case 115: {
							const tempArg = args[++a];
							if (typeof tempArg === "number") tempStr = formatNumber(stylizeNoColor, tempArg, numericSeparator);
							else if (typeof tempArg === "bigint") tempStr = formatBigInt(stylizeNoColor, tempArg, numericSeparator);
							else if (typeof tempArg !== "object" || tempArg === null || !hasBuiltInToString(tempArg)) tempStr = String(tempArg);
							else tempStr = inspect(tempArg, { ...inspectOptions, compact: 3, colors: false, depth: 0 });
							break;
						}
						case 106:
							tempStr = tryStringify(args[++a]);
							break;
						case 100: {
							const tempNum = args[++a];
							if (typeof tempNum === "bigint") tempStr = formatBigInt(stylizeNoColor, tempNum, numericSeparator);
							else if (typeof tempNum === "symbol") tempStr = "NaN";
							else tempStr = formatNumber(stylizeNoColor, Number(tempNum), numericSeparator);
							break;
						}
						case 79:
							tempStr = inspect(args[++a], inspectOptions);
							break;
						case 111:
							tempStr = inspect(args[++a], { ...inspectOptions, showHidden: true, showProxy: true, depth: 4 });
							break;
						case 105: {
							const tempInteger = args[++a];
							if (typeof tempInteger === "bigint") tempStr = formatBigInt(stylizeNoColor, tempInteger, numericSeparator);
							else if (typeof tempInteger === "symbol") tempStr = "NaN";
							else tempStr = formatNumber(stylizeNoColor, Number.parseInt(tempInteger), numericSeparator);
							break;
						}
						case 102: {
							const tempFloat = args[++a];
							if (typeof tempFloat === "symbol") tempStr = "NaN";
							else tempStr = formatNumber(stylizeNoColor, Number.parseFloat(tempFloat), numericSeparator);
							break;
						}
						case 99:
							a += 1;
							tempStr = "";
							break;
						case 37:
							str += first.slice(lastPos, i);
							lastPos = i + 1;
							continue;
						default:
							continue;
					}
					if (lastPos !== i - 1) str += first.slice(lastPos, i - 1);
					str += tempStr;
					lastPos = i + 1;
				} else if (nextChar === 37) {
					str += first.slice(lastPos, i);
					lastPos = i + 1;
				}
			}
		}
		if (lastPos !== 0) {
			a++;
			join = " ";
			if (lastPos < first.length) str += first.slice(lastPos);
		}
	}
	while (a < args.length) {
		const value = args[a];
		str += join;
		str += typeof value !== "string" ? inspect(value, inspectOptions) : value;
		join = " ";
		a++;
	}
	return str;
}

export default { inspect, format, formatWithOptions, inspectDefaultOptions, customInspectSymbol, strEscape, getStringWidth, getConstructorName, isError, functionKind, colors, styles };
