// node:util — formatting and inspection (internal:util/inspect), deep equality, and the
// function helpers: `inherits`, `promisify`, `callbackify`, `deprecate`, `debuglog`;
// plus `types` (node:util/types), `parseArgs`, `styleText`, `MIMEType`, `parseEnv`,
// `diff`, `getCallSites` (from Python frames) and the libuv error map.
//
// `parseEnv` follows Node's src/node_dotenv.cc; the rest is ported from Node.js
// lib/util.js and lib/internal/util.js.

import * as builtins from "py:builtins";
import * as sys from "py:sys";
import { myersDiff } from "internal:assert/myers-diff";
import { TextDecoder, TextEncoder } from "internal:encoding";
import { invalidArgType, invalidArgValue, outOfRange, uvErrorMap } from "internal:errors";
import { AbortController, AbortSignal } from "internal:event-target";
import { MIMEParams, MIMEType } from "internal:mime";
import { lazyModule } from "internal:pyutil";
import { isDeepStrictEqual } from "internal:util/comparisons";
import {
	colors,
	customInspectSymbol,
	format,
	formatWithOptions,
	inspect,
	inspectDefaultOptions,
	styles,
} from "internal:util/inspect";
import { parseArgs } from "internal:util/parse-args";
import {
	kValidateObjectAllowObjects,
	validateAbortSignal,
	validateBoolean,
	validateFunction,
	validateInteger,
	validateNumber,
	validateObject,
	validateOneOf,
	validateString,
	validateStringArray,
} from "internal:validators";
import { constants as osConstants } from "node:os";
import types from "node:util/types";
import { SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const inspectFunction = inspect as Dynamic;
inspectFunction.custom = customInspectSymbol;
inspectFunction.defaultOptions = inspectDefaultOptions;
inspectFunction.colors = colors;
inspectFunction.styles = styles;

export { format, formatWithOptions, inspect, isDeepStrictEqual, MIMEParams, MIMEType, parseArgs, TextDecoder, TextEncoder, types };

const kCustomPromisify = SymbolFor("nodejs.util.promisify.custom");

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
	if (superCtor.prototype === undefined) throw invalidArgType("superCtor.prototype", "Object", superCtor.prototype);
	ctor.super_ = superCtor;
	Object.setPrototypeOf(ctor.prototype, superCtor.prototype);
}

const warnedCodes = new Set<string>();

/** `deprecate(fn, message[, code])`: `fn` emitting a `DeprecationWarning` on its first call. */
export function deprecate(fn: Dynamic, message: string, code?: string): Dynamic {
	validateFunction(fn, "fn");
	if (code !== undefined) validateString(code, "code");
	let warned = false;
	return function (this: unknown, ...args: Dynamic[]): Dynamic {
		if (!process.noDeprecation && !warned && !(code !== undefined && warnedCodes.has(code))) {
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

export const isArray = deprecate(
	(value: unknown): boolean => Array.isArray(value),
	"The `util.isArray` API is deprecated. Please use `Array.isArray()` instead.",
	"DEP0044",
);

/** `util._extend(target, source)`: own enumerable properties of `source` copied onto `target` (deprecated). */
export const _extend = deprecate(
	(target: Dynamic, source: Dynamic): Dynamic => {
		if (source === null || typeof source !== "object") return target;
		const keys = Object.keys(source);
		let i = keys.length;
		while (i--) target[keys[i]] = source[keys[i]];
		return target;
	},
	"The `util._extend` API is deprecated. Please use Object.assign() instead.",
	"DEP0060",
);

let systemErrorMap: Map<number, [string, string]> | undefined;

/** libuv's error map: negative error number → `[name, message]`. */
export function getSystemErrorMap(): Map<number, [string, string]> {
	systemErrorMap ??= uvErrorMap();
	return new Map(systemErrorMap);
}

function systemErrorEntry(err: unknown): [string, string] | undefined {
	validateNumber(err, "err");
	if (err >= 0 || !Number.isSafeInteger(err)) throw outOfRange("err", "a negative integer", err);
	systemErrorMap ??= uvErrorMap();
	return systemErrorMap.get(err);
}

/** The libuv error name of errno `err` (a negative number), e.g. `ENOENT`. */
export function getSystemErrorName(err: number): string {
	return systemErrorEntry(err)?.[0] ?? `Unknown system error ${err}`;
}

/** The libuv message of errno `err` (a negative number). */
export function getSystemErrorMessage(err: number): string {
	return systemErrorEntry(err)?.[1] ?? `Unknown system error ${err}`;
}

/** `util._errnoException(err, syscall, original)`: Node's ErrnoException for a negative libuv error. */
export function _errnoException(err: number, syscall: string, original?: string): Error {
	const code = getSystemErrorName(err);
	const error: Dynamic = new Error(original ? `${syscall} ${code} ${original}` : `${syscall} ${code}`);
	error.errno = err;
	error.code = code;
	error.syscall = syscall;
	return error;
}

/** `util._exceptionWithHostPort(err, syscall, address, port, additional)`. */
export function _exceptionWithHostPort(err: number, syscall: string, address: string, port?: number, additional?: string): Error {
	const code = getSystemErrorName(err);
	let details = port !== undefined && port > 0 ? `${address}:${port}` : address;
	if (additional) details += ` - Local (${additional})`;
	const error: Dynamic = new Error(`${syscall} ${code} ${details}`);
	error.errno = err;
	error.code = code;
	error.syscall = syscall;
	error.address = address;
	if (port) error.port = port;
	return error;
}

/** `util.convertProcessSignalToExitCode(signal)`: `128 + signal number`. */
export function convertProcessSignalToExitCode(signalCode: string): number {
	validateOneOf(signalCode, "signalCode", Object.keys(osConstants.signals));
	return 128 + osConstants.signals[signalCode];
}

/** `util.toUSVString(input)`: lone surrogates become U+FFFD. */
export function toUSVString(input: unknown): string {
	return `${input}`.replace(/[\uD800-\uDBFF](?![\uDC00-\uDFFF])|(?<![\uD800-\uDBFF])[\uDC00-\uDFFF]/g, "\uFFFD");
}

const kEscape = "\u001b[";
const kEscapeEnd = "m";
const kDimCode = 2;
const kBoldCode = 1;
const hexColorRegExp = /^#(?:[0-9a-fA-F]{3}|[0-9a-fA-F]{6})$/;

interface Style {
	openSeq: string;
	closeSeq: string;
	keepClose: boolean;
}

let styleCache: Record<string, Style> | undefined;

function getStyleCache(): Record<string, Style> {
	if (styleCache === undefined) {
		styleCache = Object.create(null) as Record<string, Style>;
		for (const key of Object.getOwnPropertyNames(colors)) {
			const [openNum, closeNum] = colors[key];
			styleCache[key] = {
				openSeq: kEscape + openNum + kEscapeEnd,
				closeSeq: kEscape + closeNum + kEscapeEnd,
				keepClose: openNum === kDimCode || openNum === kBoldCode,
			};
		}
	}
	return styleCache;
}

/** Re-opens a style after each inner close sequence, so nested styles keep applying. */
function replaceCloseCode(str: string, closeSeq: string, openSeq: string, keepClose: boolean): string {
	let index = str.indexOf(closeSeq);
	if (index === -1) return str;
	let result = "";
	let lastIndex = 0;
	const replacement = keepClose ? closeSeq + openSeq : openSeq;
	do {
		const afterClose = index + closeSeq.length;
		if (afterClose >= str.length) break;
		result += str.slice(lastIndex, index) + replacement;
		lastIndex = afterClose;
		index = str.indexOf(closeSeq, lastIndex);
	} while (index !== -1);
	return result + str.slice(lastIndex);
}

/** Whether `stream` (stdout by default) is a TTY that colors apply to. */
function shouldColorize(stream: Dynamic): boolean {
	if (process.env.FORCE_COLOR !== undefined) return process.env.FORCE_COLOR !== "0" && process.env.FORCE_COLOR !== "false";
	if (process.env.NO_COLOR !== undefined || process.env.NODE_DISABLE_COLORS !== undefined) return false;
	return Boolean(stream?.isTTY) && (typeof stream.hasColors !== "function" || stream.hasColors());
}

/** `util.styleText(format, text, {validateStream, stream})`. */
export function styleText(format: string | string[], text: string, options?: Dynamic): string {
	const validateStream = options?.validateStream ?? true;
	const cache = getStyleCache();
	if (!validateStream && typeof format === "string" && typeof text === "string") {
		if (format === "none") return text;
		const style = cache[format];
		if (style !== undefined) return style.openSeq + replaceCloseCode(text, style.closeSeq, style.openSeq, style.keepClose) + style.closeSeq;
	}
	validateString(text, "text");
	if (options !== undefined) validateObject(options, "options");
	validateBoolean(validateStream, "options.validateStream");
	let skipColorize = false;
	if (validateStream) {
		const stream = options?.stream ?? process.stdout;
		if (stream === null || typeof stream !== "object" || typeof stream.write !== "function") {
			throw invalidArgType("stream", ["ReadableStream", "WritableStream", "Stream"], stream);
		}
		skipColorize = !shouldColorize(stream);
	}
	const formatArray = Array.isArray(format) ? format : [format];
	let openCodes = "";
	let closeCodes = "";
	let processedText = text;
	for (const key of formatArray) {
		if (key === "none") continue;
		if (typeof key === "string" && hexColorRegExp.test(key)) {
			if (skipColorize) continue;
			const hex = key.length === 4 ? key[1] + key[1] + key[2] + key[2] + key[3] + key[3] : key.slice(1);
			const openSeq = `${kEscape}38;2;${parseInt(hex.slice(0, 2), 16)};${parseInt(hex.slice(2, 4), 16)};${parseInt(hex.slice(4, 6), 16)}${kEscapeEnd}`;
			const closeSeq = `${kEscape}39${kEscapeEnd}`;
			openCodes += openSeq;
			closeCodes = closeSeq + closeCodes;
			processedText = replaceCloseCode(processedText, closeSeq, openSeq, false);
			continue;
		}
		const style = cache[key];
		if (style === undefined) {
			if (typeof key === "string" && key[0] === "#") {
				throw invalidArgValue("format", key, "must be a valid hex color (#RGB or #RRGGBB)");
			}
			validateOneOf(key, "format", Object.getOwnPropertyNames(colors));
		}
		openCodes += style.openSeq;
		closeCodes = style.closeSeq + closeCodes;
		processedText = replaceCloseCode(processedText, style.closeSeq, style.openSeq, style.keepClose);
	}
	if (skipColorize) return text;
	return `${openCodes}${processedText}${closeCodes}`;
}

function trimSpaces(text: string): string {
	return text.replace(/^[ \n\t]+|[ \n\t]+$/g, "");
}

/**
 * `util.parseEnv(content)`: the variables of a `.env` file, keys in byte order (Node keeps
 * them in a `std::map`). Double-quoted values expand `\n`; quoted values may span lines;
 * unquoted values end at `#`.
 */
export function parseEnv(content: string): Record<string, string> {
	validateString(content, "content");
	const store = new Map<string, string>();
	let rest = trimSpaces(content.replace(/\r/g, ""));
	while (rest !== "") {
		if (rest[0] === "\n" || rest[0] === "#") {
			const newline = rest.indexOf("\n");
			if (newline === -1) break;
			rest = trimSpaces(rest.slice(newline + 1));
			continue;
		}
		const equal = rest.indexOf("=");
		if (equal === -1) break;
		const lineEnd = rest.indexOf("\n");
		if (lineEnd !== -1 && lineEnd < equal) {
			// A line without `=` is ignored.
			rest = trimSpaces(rest.slice(lineEnd + 1));
			continue;
		}
		let key = trimSpaces(rest.slice(0, equal));
		rest = rest.slice(equal + 1);
		if (rest === "" || rest[0] === "\n") {
			if (key !== "") store.set(key, "");
			continue;
		}
		rest = trimSpaces(rest);
		if (key === "") {
			const newline = rest.indexOf("\n");
			if (newline === -1) break;
			rest = trimSpaces(rest.slice(newline + 1));
			continue;
		}
		if (key.startsWith("export ")) key = trimSpaces(key.slice(7));
		const quote = rest[0];
		const closingQuote = quote === "'" || quote === '"' || quote === "`" ? rest.indexOf(quote, 1) : -1;
		if (quote === '"' && closingQuote !== -1) {
			store.set(key, rest.slice(1, closingQuote).replaceAll("\\n", "\n"));
			const newline = rest.indexOf("\n", closingQuote + 1);
			rest = newline === -1 ? "" : trimSpaces(rest.slice(newline + 1));
			continue;
		}
		if (quote === "'" || quote === '"' || quote === "`") {
			if (closingQuote === -1) {
				// An unterminated quote keeps the rest of the line, quote included.
				const newline = rest.indexOf("\n");
				store.set(key, newline === -1 ? rest : rest.slice(0, newline));
				rest = newline === -1 ? "" : rest.slice(newline);
			} else {
				store.set(key, rest.slice(1, closingQuote));
				const newline = rest.indexOf("\n", closingQuote + 1);
				rest = newline === -1 ? "" : rest.slice(newline);
			}
		} else {
			const newline = rest.indexOf("\n");
			let value = newline === -1 ? rest : rest.slice(0, newline);
			const hash = value.indexOf("#");
			if (hash !== -1) value = value.slice(0, hash);
			store.set(key, trimSpaces(value));
			rest = newline === -1 ? "" : rest.slice(newline);
		}
		rest = trimSpaces(rest);
	}
	const result: Record<string, string> = {};
	for (const key of [...store.keys()].sort()) result[key] = store.get(key) as string;
	return result;
}

/** `util.diff(actual, expected)`: Myers diff entries `[operation, value]` (-1 delete, 0 equal, 1 insert). */
export function diff(actual: string | string[], expected: string | string[]): [number, string][] {
	if (actual === expected) return [];
	if (Array.isArray(actual)) validateStringArray(actual, "actual");
	else validateString(actual, "actual");
	if (Array.isArray(expected)) validateStringArray(expected, "expected");
	else validateString(expected, "expected");
	const left = typeof actual === "string" ? [...actual] : actual;
	const right = typeof expected === "string" ? [...expected] : expected;
	return myersDiff(left, right).reverse();
}

const scriptIds = new Map<string, string>();

/**
 * `util.getCallSites(frameCount = 10, options)`: the caller's stack, innermost first, from
 * Python frames. Columns come from the code's position table; x2 has no source maps, so
 * `options.sourceMap` is validated only.
 */
export function getCallSites(frameCount: Dynamic = 10, options?: Dynamic): Dynamic[] {
	if (options === undefined) {
		if (typeof frameCount === "object") {
			options = frameCount;
			validateObject(options, "options");
			if (options.sourceMap !== undefined) validateBoolean(options.sourceMap, "options.sourceMap");
			frameCount = 10;
		}
	} else {
		validateObject(options, "options");
		if (options.sourceMap !== undefined) validateBoolean(options.sourceMap, "options.sourceMap");
	}
	validateInteger(frameCount, "frameCount", 1, 200);
	const sites: Dynamic[] = [];
	let frame: Dynamic = sys._getframe(1);
	while (frame !== null && sites.length < frameCount) {
		const code = frame.f_code;
		const scriptName: string = code.co_filename;
		let scriptId = scriptIds.get(scriptName);
		if (scriptId === undefined) {
			scriptId = String(scriptIds.size + 1);
			scriptIds.set(scriptName, scriptId);
		}
		const position: Dynamic = builtins.list(code.co_positions())[Math.floor(frame.f_lasti / 2)];
		const column = position !== undefined && position[2] !== null ? position[2] + 1 : 0;
		const site: Dynamic = Object.create(null);
		site.functionName = code.co_name === "<module>" ? "" : code.co_name;
		site.scriptId = scriptId;
		site.scriptName = scriptName;
		site.lineNumber = frame.f_lineno;
		site.columnNumber = column;
		site.column = column;
		sites.push(site);
		frame = frame.f_back;
	}
	return sites;
}

/** `util.transferableAbortSignal(signal)`: marks `signal` transferable and returns it. */
export function transferableAbortSignal(signal: unknown): AbortSignal {
	if (!(signal instanceof AbortSignal)) throw invalidArgType("signal", "AbortSignal", signal);
	return signal;
}

/** `util.transferableAbortController()`: an AbortController whose signal is transferable. */
export function transferableAbortController(): AbortController {
	const controller = new AbortController();
	transferableAbortSignal(controller.signal);
	return controller;
}

/**
 * `util.aborted(signal, resource)`: resolves once `signal` aborts. Node drops the listener
 * when `resource` is collected; here the listener lives as long as the signal.
 */
export function aborted(signal: Dynamic, resource: unknown): Promise<void> {
	if (signal === undefined) throw invalidArgType("signal", "AbortSignal", signal);
	validateAbortSignal(signal, "signal");
	validateObject(resource, "resource", kValidateObjectAllowObjects);
	if (signal.aborted) return Promise.resolve();
	const { promise, resolve } = Promise.withResolvers<void>();
	signal.addEventListener("abort", () => resolve(), { once: true });
	return promise;
}

const signalModule = lazyModule("signal");
const tracebackModule = lazyModule("traceback");
let traceSigIntHandler: Dynamic;

/**
 * `util.setTraceSigInt(enable)`: on SIGINT, print the interrupted stack to stderr before the
 * default action (the `--trace-sigint` behaviour).
 */
export function setTraceSigInt(enable: boolean): void {
	validateBoolean(enable, "enable");
	const signal: Dynamic = signalModule();
	if (!enable) {
		if (traceSigIntHandler !== undefined) {
			signal.signal(signal.SIGINT, signal.default_int_handler);
			traceSigIntHandler = undefined;
		}
		return;
	}
	if (traceSigIntHandler !== undefined) return;
	traceSigIntHandler = (_signum: number, frame: Dynamic): void => {
		sys.stderr.write("KEYBOARD_INTERRUPTED: Script execution was interrupted by `SIGINT`\n");
		(tracebackModule() as Dynamic).print_stack(frame, null, sys.stderr);
		signal.signal(signal.SIGINT, signal.SIG_DFL);
		traceSigIntHandler = undefined;
		signal.raise_signal(signal.SIGINT);
	};
	signal.signal(signal.SIGINT, traceSigIntHandler);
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

export default {
	_errnoException,
	_exceptionWithHostPort,
	_extend,
	callbackify,
	convertProcessSignalToExitCode,
	debug,
	debuglog,
	deprecate,
	format,
	styleText,
	formatWithOptions,
	getCallSites,
	getSystemErrorMap,
	getSystemErrorName,
	getSystemErrorMessage,
	inherits,
	inspect,
	isArray,
	isDeepStrictEqual,
	promisify,
	stripVTControlCharacters,
	toUSVString,
	transferableAbortSignal,
	transferableAbortController,
	aborted,
	types,
	parseEnv,
	parseArgs,
	TextDecoder,
	TextEncoder,
	MIMEType,
	MIMEParams,
	diff,
	setTraceSigInt,
};
