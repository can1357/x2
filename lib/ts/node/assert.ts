// node:assert — Node's assertion library.
//
// Ported from Node.js lib/assert.js, lib/internal/assert/assertion_error.js,
// lib/internal/assert/myers_diff.js and lib/internal/assert/utils.js.
//
// assert.js: Originally from narwhal.js (http://narwhaljs.org)
// Copyright (c) 2009 Thomas Robinson <280north.com>
//
// Permission is hereby granted, free of charge, to any person obtaining a copy
// of this software and associated documentation files (the 'Software'), to
// deal in the Software without restriction, including without limitation the
// rights to use, copy, modify, merge, publish, distribute, sublicense, and/or
// sell copies of the Software, and to permit persons to whom the Software is
// furnished to do so, subject to the following conditions:
//
// The above copyright notice and this permission notice shall be included in
// all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED 'AS IS', WITHOUT WARRANTY OF ANY KIND, EXPRESS OR
// IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF MERCHANTABILITY,
// FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN NO EVENT SHALL THE
// AUTHORS BE LIABLE FOR ANY CLAIM, DAMAGES OR OTHER LIABILITY, WHETHER IN AN
// ACTION OF CONTRACT, TORT OR OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION
// WITH THE SOFTWARE OR THE USE OR OTHER DEALINGS IN THE SOFTWARE.
//
// Remaining files: Copyright Joyent, Inc. and other Node contributors, under the
// same MIT terms.
//
// x2 differences (runtime object model, not policy):
// - Errors carry no stack traces; `assert(value)` recovers the failing call
//   expression from the caller's Python frame (`co_positions` + `linecache`) for
//   Node's "The expression evaluated to a falsy value" message.
// - Error classes have no `.prototype`; class checks in `throws`/`rejects` use the
//   runtime's `instanceof`/`issubclass`, and Python exception classes count as error
//   classes.
// - `rejects`/`doesNotReject` need the runtime's `Promise` and `async` functions.
// - `Assert()` without `new` cannot be detected (`new.target` is unavailable).

import * as builtins from "py:builtins";
import * as linecache from "py:linecache";
import * as sys from "py:sys";
import { ambiguousArgument, invalidArgType, invalidArgValue, invalidReturnValue, missingArgs, outOfRange } from "internal:errors";
import { colors, stderrColumns, stderrIsTTY } from "internal:tty";
import { isDeepEqual, isDeepStrictEqual, isPartialStrictEqual } from "internal:util/comparisons";
import { customInspectSymbol, format, getConstructorName, inspect, isError } from "internal:util/inspect";
import { validateFunction, validateObject, validateOneOf } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

interface AssertOptions {
	diff?: "simple" | "full";
	strict?: boolean;
	skipPrototype?: boolean;
}

// ---------------------------------------------------------------------------------------
// Myers diff (internal/assert/myers_diff)
// ---------------------------------------------------------------------------------------

const kNopLinesToCollapse = 5;
const DELETE = -1;
const NOP = 0;
const INSERT = 1;

type DiffEntry = [number, string];

function areLinesEqual(actual: string, expected: string, checkCommaDisparity: boolean): boolean {
	if (actual === expected) return true;
	if (checkCommaDisparity) return `${actual},` === expected || actual === `${expected},`;
	return false;
}

function myersDiff(actual: string[], expected: string[], checkCommaDisparity = false): DiffEntry[] {
	const actualLength = actual.length;
	const expectedLength = expected.length;
	const max = actualLength + expectedLength;
	if (max > 2 ** 31 - 1) throw outOfRange("myersDiff input size", "< 2^31", max);
	const v: number[] = new Array(2 * max + 1).fill(0);
	const trace: number[][] = [];
	for (let diffLevel = 0; diffLevel <= max; diffLevel++) {
		trace.push(v.slice());
		for (let diagonalIndex = -diffLevel; diagonalIndex <= diffLevel; diagonalIndex += 2) {
			const offset = diagonalIndex + max;
			const previousOffset = v[offset - 1];
			const nextOffset = v[offset + 1];
			let x = diagonalIndex === -diffLevel || (diagonalIndex !== diffLevel && previousOffset < nextOffset) ? nextOffset : previousOffset + 1;
			let y = x - diagonalIndex;
			while (x < actualLength && y < expectedLength && areLinesEqual(actual[x], expected[y], checkCommaDisparity)) {
				x++;
				y++;
			}
			v[offset] = x;
			if (x >= actualLength && y >= expectedLength) return backtrack(trace, actual, expected, checkCommaDisparity);
		}
	}
	return [];
}

function backtrack(trace: number[][], actual: string[], expected: string[], checkCommaDisparity: boolean): DiffEntry[] {
	const max = actual.length + expected.length;
	let x = actual.length;
	let y = expected.length;
	const result: DiffEntry[] = [];
	for (let diffLevel = trace.length - 1; diffLevel >= 0; diffLevel--) {
		const v = trace[diffLevel];
		const diagonalIndex = x - y;
		const offset = diagonalIndex + max;
		const prevDiagonalIndex =
			diagonalIndex === -diffLevel || (diagonalIndex !== diffLevel && v[offset - 1] < v[offset + 1]) ? diagonalIndex + 1 : diagonalIndex - 1;
		const prevX = v[prevDiagonalIndex + max];
		const prevY = prevX - prevDiagonalIndex;
		while (x > prevX && y > prevY) {
			const actualItem = actual[x - 1];
			const value = checkCommaDisparity && !actualItem.endsWith(",") ? expected[y - 1] : actualItem;
			result.push([NOP, value]);
			x--;
			y--;
		}
		if (diffLevel > 0) {
			if (x > prevX) result.push([INSERT, actual[--x]]);
			else result.push([DELETE, expected[--y]]);
		}
	}
	return result;
}

function printSimpleMyersDiff(diff: DiffEntry[]): string {
	let message = "";
	for (let diffIdx = diff.length - 1; diffIdx >= 0; diffIdx--) {
		const operation = diff[diffIdx][0];
		const value = diff[diffIdx][1];
		let color = colors.white;
		if (operation === INSERT) color = colors.green;
		else if (operation === DELETE) color = colors.red;
		message += `${color}${value}${colors.white}`;
	}
	return `\n${message}`;
}

function printMyersDiff(diff: DiffEntry[], operator: string): { message: string; skipped: boolean } {
	let message = "";
	let skipped = false;
	let nopCount = 0;
	for (let diffIdx = diff.length - 1; diffIdx >= 0; diffIdx--) {
		const operation = diff[diffIdx][0];
		const value = diff[diffIdx][1];
		const previousOperation = diffIdx < diff.length - 1 ? diff[diffIdx + 1][0] : null;
		if (previousOperation === NOP && operation !== previousOperation) {
			if (nopCount === kNopLinesToCollapse + 1) {
				message += `${colors.white}  ${diff[diffIdx + 1][1]}\n`;
			} else if (nopCount === kNopLinesToCollapse + 2) {
				message += `${colors.white}  ${diff[diffIdx + 2][1]}\n`;
				message += `${colors.white}  ${diff[diffIdx + 1][1]}\n`;
			} else if (nopCount >= kNopLinesToCollapse + 3) {
				message += `${colors.blue}...${colors.white}\n`;
				message += `${colors.white}  ${diff[diffIdx + 1][1]}\n`;
				skipped = true;
			}
			nopCount = 0;
		}
		if (operation === INSERT) {
			if (operator === "partialDeepStrictEqual") message += `${colors.gray}${colors.hasColors ? " " : "+"} ${value}${colors.white}\n`;
			else message += `${colors.green}+${colors.white} ${value}\n`;
		} else if (operation === DELETE) {
			message += `${colors.red}-${colors.white} ${value}\n`;
		} else if (operation === NOP) {
			if (nopCount < kNopLinesToCollapse) message += `${colors.white}  ${value}\n`;
			nopCount++;
		}
	}
	return { message: `\n${message.trimEnd()}`, skipped };
}

// ---------------------------------------------------------------------------------------
// AssertionError (internal/assert/assertion_error)
// ---------------------------------------------------------------------------------------

const kReadableOperator: { [operator: string]: string } = {
	deepStrictEqual: "Expected values to be strictly deep-equal:",
	partialDeepStrictEqual: "Expected values to be partially and strictly deep-equal:",
	strictEqual: "Expected values to be strictly equal:",
	strictEqualObject: 'Expected "actual" to be reference-equal to "expected":',
	deepEqual: "Expected values to be loosely deep-equal:",
	notDeepStrictEqual: 'Expected "actual" not to be strictly deep-equal to:',
	notStrictEqual: 'Expected "actual" to be strictly unequal to:',
	notStrictEqualObject: 'Expected "actual" not to be reference-equal to "expected":',
	notDeepEqual: 'Expected "actual" not to be loosely deep-equal to:',
	notIdentical: "Values have same structure but are not reference-equal:",
	notDeepEqualUnequal: "Expected values not to be loosely deep-equal:",
};

const kMaxShortStringLength = 12;
const kMaxLongStringLength = 512;
const kMethodsWithCustomMessageDiff = ["deepStrictEqual", "strictEqual", "partialDeepStrictEqual"];

function inspectValue(val: unknown): string {
	return inspect(val, {
		compact: false,
		customInspect: false,
		depth: 1000,
		maxArrayLength: Infinity,
		showHidden: false,
		showProxy: false,
		sorted: true,
		getters: true,
	});
}

function checkOperator(actual: unknown, expected: unknown, operator: string): string {
	if (
		operator === "strictEqual" &&
		((typeof actual === "object" && actual !== null && typeof expected === "object" && expected !== null) ||
			(typeof actual === "function" && typeof expected === "function"))
	) {
		return "strictEqualObject";
	}
	return operator;
}

function getStackedDiff(actual: string, expected: string): { message: string; header?: string; skipped?: boolean } {
	const isStringComparison = typeof actual === "string" && typeof expected === "string";
	let message = `\n${colors.green}+${colors.white} ${actual}\n${colors.red}- ${colors.white}${expected}`;
	const stringsLen = actual.length + expected.length;
	const maxTerminalLength = stderrIsTTY() ? stderrColumns() : 80;
	const showIndicator = isStringComparison && stringsLen <= maxTerminalLength;
	if (showIndicator) {
		let indicatorIdx = -1;
		for (let i = 0; i < actual.length; i++) {
			if (actual[i] !== expected[i]) {
				if (i >= 3) indicatorIdx = i;
				break;
			}
		}
		if (indicatorIdx !== -1) message += `\n${" ".repeat(indicatorIdx + 2)}^`;
	}
	return { message };
}

function getSimpleDiff(originalActual: unknown, actual: string, originalExpected: unknown, expected: string): { message: string; header?: string; skipped?: boolean } {
	let stringsLen = actual.length + expected.length;
	if (typeof originalActual === "string") stringsLen -= 2;
	if (typeof originalExpected === "string") stringsLen -= 2;
	if (stringsLen <= kMaxShortStringLength && (originalActual !== 0 || originalExpected !== 0)) {
		return { message: `${actual} !== ${expected}`, header: "" };
	}
	if (typeof originalActual === "string" && typeof originalExpected === "string" && colors.hasColors) {
		const header = `${colors.green}actual${colors.white} ${colors.red}expected${colors.white}`;
		return { message: printSimpleMyersDiff(myersDiff(actual.split(""), expected.split(""))), header, skipped: false };
	}
	return getStackedDiff(actual, expected);
}

function isSimpleDiff(actual: unknown, inspectedActual: string[], expected: unknown, inspectedExpected: string[]): boolean {
	if (inspectedActual.length > 1 || inspectedExpected.length > 1) return false;
	return typeof actual !== "object" || actual === null || typeof expected !== "object" || expected === null;
}

function createErrDiff(actual: Dynamic, expected: Dynamic, operator: string, customMessage: unknown, diffType = "simple"): string {
	operator = checkOperator(actual, expected, operator);
	let skipped = false;
	let message = "";
	const inspectedActual = inspectValue(actual);
	const inspectedExpected = inspectValue(expected);
	const inspectedSplitActual = inspectedActual.split("\n");
	const inspectedSplitExpected = inspectedExpected.split("\n");
	let header = `${colors.green}+ actual${colors.white} ${colors.red}- expected${colors.white}`;
	if (isSimpleDiff(actual, inspectedSplitActual, expected, inspectedSplitExpected)) {
		const simpleDiff = getSimpleDiff(actual, inspectedSplitActual[0], expected, inspectedSplitExpected[0]);
		message = simpleDiff.message;
		if (typeof simpleDiff.header !== "undefined") header = simpleDiff.header;
		if (simpleDiff.skipped) skipped = true;
	} else if (inspectedActual === inspectedExpected) {
		operator = "notIdentical";
		if (inspectedSplitActual.length > 50 && diffType !== "full") {
			message = `${inspectedSplitActual.slice(0, 50).join("\n")}\n...}`;
			skipped = true;
		} else {
			message = inspectedSplitActual.join("\n");
		}
		header = "";
	} else {
		const checkCommaDisparity = actual != null && typeof actual === "object";
		const myersDiffMessage = printMyersDiff(myersDiff(inspectedSplitActual, inspectedSplitExpected, checkCommaDisparity), operator);
		message = myersDiffMessage.message;
		if (operator === "partialDeepStrictEqual") {
			header = `${colors.gray}${colors.hasColors ? "" : "+ "}actual${colors.white} ${colors.red}- expected${colors.white}`;
		}
		if (myersDiffMessage.skipped) skipped = true;
	}
	const headerMessage = `${customMessage || kReadableOperator[operator]}\n${header}`;
	const skippedMessage = skipped ? "\n... Skipped lines" : "";
	return `${headerMessage}${skippedMessage}\n${message}\n`;
}

function addEllipsis(string: string): string {
	const lines = string.split("\n", 11);
	if (lines.length > 10) return `${lines.slice(0, 10).join("\n")}\n...`;
	if (string.length > kMaxLongStringLength) return `${string.slice(kMaxLongStringLength)}...`;
	return string;
}

/** The message Node composes for an AssertionError without a custom message. */
function generatedAssertionMessage(actual: Dynamic, expected: Dynamic, operator: string, diff: string): string {
	if (kMethodsWithCustomMessageDiff.includes(operator)) return createErrDiff(actual, expected, operator, undefined, diff);
	if (operator === "notDeepStrictEqual" || operator === "notStrictEqual") {
		let base = kReadableOperator[operator];
		const res = inspectValue(actual).split("\n");
		if (operator === "notStrictEqual" && ((typeof actual === "object" && actual !== null) || typeof actual === "function")) {
			base = kReadableOperator.notStrictEqualObject;
		}
		if (res.length > 50 && diff !== "full") {
			res[46] = `${colors.blue}...${colors.white}`;
			while (res.length > 47) res.pop();
		}
		if (res.length === 1) return `${base}${res[0].length > 5 ? "\n\n" : " "}${res[0]}`;
		return `${base}\n\n${res.join("\n")}\n`;
	}
	let res = inspectValue(actual);
	let other = inspectValue(expected);
	const knownOperator = kReadableOperator[operator];
	if (operator === "notDeepEqual" && res === other) {
		res = `${knownOperator}\n\n${res}`;
		if (res.length > 1024 && diff !== "full") res = `${res.slice(0, 1021)}...`;
		return res;
	}
	if (res.length > kMaxLongStringLength && diff !== "full") res = `${res.slice(0, 509)}...`;
	if (other.length > kMaxLongStringLength && diff !== "full") other = `${other.slice(0, 509)}...`;
	if (operator === "deepEqual") {
		res = `${knownOperator}\n\n${res}\n\nshould loosely deep-equal\n\n`;
	} else {
		const newOp = kReadableOperator[`${operator}Unequal`];
		if (newOp) res = `${newOp}\n\n${res}\n\nshould not loosely deep-equal\n\n`;
		else other = ` ${operator} ${other}`;
	}
	return `${res}${other}`;
}

interface AssertionErrorOptions {
	message?: unknown;
	actual?: unknown;
	expected?: unknown;
	operator?: string;
	details?: { message?: unknown; actual?: unknown; expected?: unknown; operator?: string; stack?: unknown }[];
	diff?: "simple" | "full";
	stackStartFn?: unknown;
	stackStartFunction?: unknown;
}

function assertionMessage(options: AssertionErrorOptions): string {
	validateObject(options, "options");
	const message = options.message;
	const operator = options.operator as string;
	const diff = options.diff ?? "simple";
	if (message != null) {
		if (kMethodsWithCustomMessageDiff.includes(operator)) return createErrDiff(options.actual, options.expected, operator, message, diff);
		return String(message);
	}
	colors.refresh();
	return generatedAssertionMessage(options.actual, options.expected, operator, diff);
}

export class AssertionError extends Error {
	generatedMessage: boolean;
	code: string;
	actual: unknown;
	expected: unknown;
	operator: string | undefined;
	diff: string;

	constructor(options: AssertionErrorOptions) {
		super(assertionMessage(options));
		this.generatedMessage = !options.message;
		this.code = "ERR_ASSERTION";
		const self: Dynamic = this;
		if (options.details) {
			this.actual = undefined;
			this.expected = undefined;
			this.operator = undefined;
			for (let i = 0; i < options.details.length; i++) {
				self[`message ${i}`] = options.details[i].message;
				self[`actual ${i}`] = options.details[i].actual;
				self[`expected ${i}`] = options.details[i].expected;
				self[`operator ${i}`] = options.details[i].operator;
				self[`stack trace ${i}`] = options.details[i].stack;
			}
		} else {
			this.actual = options.actual;
			this.expected = options.expected;
			this.operator = options.operator;
		}
		this.name = "AssertionError";
		this.diff = options.diff ?? "simple";
	}

	toString(): string {
		return `${this.name} [${this.code}]: ${this.message}`;
	}
}

if (customInspectSymbol !== undefined) {
	(AssertionError as Dynamic)[customInspectSymbol] = function (this: Dynamic, _recurseTimes: number, ctx: Dynamic): string {
		const tmpActual = this.actual;
		const tmpExpected = this.expected;
		if (typeof this.actual === "string") this.actual = addEllipsis(this.actual);
		if (typeof this.expected === "string") this.expected = addEllipsis(this.expected);
		const result = inspect(this, { ...ctx, customInspect: false, depth: 0 });
		this.actual = tmpActual;
		this.expected = tmpExpected;
		return result;
	};
}

// ---------------------------------------------------------------------------------------
// innerOk / innerFail (internal/assert/utils)
// ---------------------------------------------------------------------------------------

const escapeSequencesRegExp = /[\x00-\x08\x0b\x0c\x0e-\x1f]/g;
const escapeMeta = [
	"\\u0000", "\\u0001", "\\u0002", "\\u0003", "\\u0004", "\\u0005", "\\u0006", "\\u0007", "\\b", "",
	"", "\\u000b", "\\f", "", "\\u000e", "\\u000f", "\\u0010", "\\u0011", "\\u0012", "\\u0013",
	"\\u0014", "\\u0015", "\\u0016", "\\u0017", "\\u0018", "\\u0019", "\\u001a", "\\u001b", "\\u001c", "\\u001d",
	"\\u001e", "\\u001f",
];

/** This module's code filename; frames from it are skipped when locating the caller. */
const ownFilename: string = sys._getframe(0).f_code.co_filename;

/**
 * Source text of the call expression that invoked the failing assertion, read from
 * the caller's frame (`co_positions()` at `f_lasti`, lines via `linecache`).
 * `undefined` when the position or source is unavailable (as Node without source).
 */
function getErrorSourceExpression(): string | undefined {
	try {
		let frame: Dynamic = sys._getframe(1);
		while (frame !== null && frame.f_code.co_filename === ownFilename) frame = frame.f_back;
		if (frame === null) return undefined;
		const code = frame.f_code;
		const positions = [...code.co_positions()];
		const position = positions[Math.floor(frame.f_lasti / 2)];
		if (position === undefined || position === null) return undefined;
		const [line, endLine, col, endCol] = [...position];
		if (line === null || endLine === null || col === null || endCol === null) return undefined;
		const lines: string[] = [];
		for (let n = line; n <= endLine; n++) lines.push(String(linecache.getline(code.co_filename, n)).replace(/\r?\n$/, ""));
		if (lines.every((l) => l === "")) return undefined;
		if (lines.length === 1) return lines[0].slice(col, endCol);
		lines[lines.length - 1] = lines[lines.length - 1].slice(0, endCol);
		lines[0] = lines[0].slice(col);
		return lines.join("\n");
	} catch {
		return undefined;
	}
}

function getErrMessage(): string | undefined {
	let source = getErrorSourceExpression();
	if (source) {
		source = source.replace(escapeSequencesRegExp, (str: string) => escapeMeta[str.charCodeAt(0)]);
		return `The expression evaluated to a falsy value:\n\n  ${source}\n`;
	}
	return undefined;
}

function errorToString(err: Dynamic): string {
	const name = err.name === undefined ? "Error" : String(err.name);
	const msg = err.message === undefined ? "" : String(err.message);
	if (name === "") return msg;
	if (msg === "") return name;
	return `${name}: ${msg}`;
}

function functionName(fn: Dynamic): string {
	if (typeof fn.name === "string") return fn.name;
	const pyName = builtins.getattr(fn, "__name__", null);
	return typeof pyName === "string" ? pyName : "";
}

interface InnerFailOptions {
	actual: unknown;
	expected: unknown;
	message: Dynamic;
	operator: string;
	diff?: "simple" | "full";
	generatedMessage?: boolean;
}

function innerFail(obj: InnerFailOptions): never {
	const parts: Dynamic[] = obj.message;
	let message: unknown;
	if (parts.length === 0) {
		message = undefined;
	} else if (typeof parts[0] === "string") {
		message = parts.length > 1 ? format(...parts) : parts[0];
	} else if (isError(parts[0])) {
		if (parts.length > 1) {
			throw ambiguousArgument(
				"message",
				`The error message was passed as error object "${errorToString(parts[0])}" has trailing arguments that would be ignored.`,
			);
		}
		throw parts[0];
	} else if (typeof parts[0] === "function") {
		if (parts.length > 1) {
			throw ambiguousArgument(
				"message",
				`The error message with function "${functionName(parts[0]) || "anonymous"}" has trailing arguments that would be ignored.`,
			);
		}
		try {
			message = parts[0](obj.actual, obj.expected);
			if (typeof message !== "string") message = undefined;
		} catch {
			message = undefined;
		}
	} else {
		throw invalidArgType("message", ["string", "function"], parts[0]);
	}
	const error = new AssertionError({ actual: obj.actual, expected: obj.expected, message, operator: obj.operator, diff: obj.diff });
	if (obj.generatedMessage !== undefined) error.generatedMessage = obj.generatedMessage;
	throw error;
}

function innerOk(args: Dynamic[]): void {
	if (!args[0]) {
		let generatedMessage = false;
		let messageArgs: Dynamic[];
		if (args.length === 0) {
			generatedMessage = true;
			messageArgs = ["No value argument passed to `assert.ok()`"];
		} else if (args.length === 1 || args[1] == null) {
			generatedMessage = true;
			const message = getErrMessage();
			messageArgs = message === undefined ? [] : [message];
		} else {
			messageArgs = args.slice(1);
		}
		innerFail({ actual: args[0], expected: true, message: messageArgs, operator: "==", generatedMessage });
	}
}

// ---------------------------------------------------------------------------------------
// Assertions
// ---------------------------------------------------------------------------------------

const NO_EXCEPTION_SENTINEL = {};

function requireTwo(args: Dynamic[]): void {
	if (args.length < 2) throw missingArgs("actual", "expected");
}

function isClass(value: unknown): boolean {
	return builtins.isinstance(value, builtins.type);
}

function isErrorClass(value: Dynamic): boolean {
	return isClass(value) && (builtins.issubclass(value, Error) || builtins.issubclass(value, builtins.BaseException));
}

class Comparison {
	constructor(obj: Dynamic, keys: string[], actual?: Dynamic) {
		const self: Dynamic = this;
		for (const key of keys) {
			if (key in obj) {
				if (actual !== undefined && typeof actual[key] === "string" && obj[key] instanceof RegExp && obj[key].exec(actual[key]) !== null) {
					self[key] = actual[key];
				} else {
					self[key] = obj[key];
				}
			}
		}
	}
}

function compareExceptionKey(opts: AssertOptions | undefined, actual: Dynamic, expected: Dynamic, key: string, message: unknown, keys: string[], fnName: string): void {
	if (!(key in actual) || !isDeepStrictEqual(actual[key], expected[key])) {
		if (!message) {
			const a = new Comparison(actual, keys);
			const b = new Comparison(expected, keys, actual);
			const err = new AssertionError({ actual: a, expected: b, operator: "deepStrictEqual", diff: opts?.diff });
			err.actual = actual;
			err.expected = expected;
			err.operator = fnName;
			throw err;
		}
		innerFail({ actual, expected, message: [message], operator: fnName, diff: opts?.diff });
	}
}

function expectedException(opts: AssertOptions | undefined, actual: Dynamic, expected: Dynamic, message: Dynamic, fnName: string): void {
	let generatedMessage = false;
	let throwError = false;
	if (typeof expected !== "function") {
		if (expected instanceof RegExp) {
			const str = String(actual);
			if (expected.exec(str) !== null) return;
			if (!message) {
				generatedMessage = true;
				message = `The input did not match the regular expression ${inspect(expected)}. Input:\n\n${inspect(str)}\n`;
			}
			throwError = true;
		} else if (typeof actual !== "object" || actual === null) {
			const err = new AssertionError({ actual, expected, message, operator: "deepStrictEqual", diff: opts?.diff });
			err.operator = fnName;
			throw err;
		} else {
			const keys = Object.keys(expected);
			if (expected instanceof Error) {
				for (const k of ["name", "message"]) if (!keys.includes(k)) keys.push(k);
			} else if (keys.length === 0) {
				throw invalidArgValue("error", expected, "may not be an empty object");
			}
			for (const key of keys) {
				if (typeof actual[key] === "string" && expected[key] instanceof RegExp && expected[key].exec(actual[key]) !== null) continue;
				compareExceptionKey(opts, actual, expected, key, message, keys, fnName);
			}
			return;
		}
	} else if (isClass(expected) && actual instanceof expected) {
		return;
	} else if (isErrorClass(expected)) {
		if (!message) {
			generatedMessage = true;
			message = `The error is expected to be an instance of "${functionName(expected)}". Received `;
			if (isError(actual)) {
				const name = getConstructorName(actual) || actual.name;
				if (functionName(expected) === name) message += "an error with identical name but a different prototype.";
				else message += `"${name}"`;
				if (actual.message) message += `\n\nError message:\n\n${actual.message}`;
			} else {
				message += `"${inspect(actual, { depth: -1 })}"`;
			}
		}
		throwError = true;
	} else {
		const res = expected.call({}, actual);
		if (res !== true) {
			if (!message) {
				generatedMessage = true;
				const name = functionName(expected) ? `"${functionName(expected)}" ` : "";
				message = `The ${name}validation function is expected to return "true". Received ${inspect(res)}`;
				if (isError(actual)) message += `\n\nCaught error:\n\n${actual}`;
			}
			throwError = true;
		}
	}
	if (throwError) {
		const err = new AssertionError({ actual, expected, message, operator: fnName, diff: opts?.diff });
		err.generatedMessage = generatedMessage;
		throw err;
	}
}

function getActual(fn: Dynamic): unknown {
	validateFunction(fn, "fn");
	try {
		fn();
	} catch (e) {
		return e;
	}
	return NO_EXCEPTION_SENTINEL;
}

function checkIsPromise(obj: Dynamic): boolean {
	const PromiseCtor = (globalThis as Dynamic).Promise;
	return (
		(typeof PromiseCtor === "function" && obj instanceof PromiseCtor) ||
		(obj !== null && typeof obj === "object" && typeof obj.then === "function" && typeof obj.catch === "function")
	);
}

async function waitForActual(promiseFn: Dynamic): Promise<unknown> {
	let resultPromise: Dynamic;
	if (typeof promiseFn === "function") {
		resultPromise = promiseFn();
		if (!checkIsPromise(resultPromise)) throw invalidReturnValue("instance of Promise", "promiseFn", resultPromise);
	} else if (checkIsPromise(promiseFn)) {
		resultPromise = promiseFn;
	} else {
		throw invalidArgType("promiseFn", ["Function", "Promise"], promiseFn);
	}
	try {
		await resultPromise;
	} catch (e) {
		return e;
	}
	return NO_EXCEPTION_SENTINEL;
}

function expectsError(opts: AssertOptions | undefined, fnName: string, actual: Dynamic, rest: Dynamic[]): void {
	let error = rest[0];
	let message = rest[1];
	if (typeof error === "string") {
		if (rest.length === 2) throw invalidArgType("error", ["Object", "Error", "Function", "RegExp"], error);
		if (typeof actual === "object" && actual !== null) {
			if (actual.message === error) {
				throw ambiguousArgument("error/message", `The error message "${actual.message}" is identical to the message.`);
			}
		} else if (actual === error) {
			throw ambiguousArgument("error/message", `The error "${actual}" is identical to the message.`);
		}
		message = error;
		error = undefined;
	} else if (error != null && typeof error !== "object" && typeof error !== "function") {
		throw invalidArgType("error", ["Object", "Error", "Function", "RegExp"], error);
	}
	if (actual === NO_EXCEPTION_SENTINEL) {
		let details = "";
		const errorName = error == null ? undefined : typeof error === "function" ? functionName(error) : error.name;
		if (errorName) details += ` (${errorName})`;
		details += message ? `: ${message}` : ".";
		const fnType = fnName === "rejects" ? "rejection" : "exception";
		innerFail({ actual: undefined, expected: error, operator: fnName, message: [`Missing expected ${fnType}${details}`], diff: opts?.diff });
	}
	if (!error) return;
	expectedException(opts, actual, error, message, fnName);
}

function hasMatchingError(actual: Dynamic, expected: Dynamic): boolean {
	if (typeof expected !== "function") {
		if (expected instanceof RegExp) return expected.exec(String(actual)) !== null;
		throw invalidArgType("expected", ["Function", "RegExp"], expected);
	}
	if (isClass(expected) && actual instanceof expected) return true;
	if (isErrorClass(expected)) return false;
	return expected.call({}, actual) === true;
}

function expectsNoError(opts: AssertOptions | undefined, fnName: string, actual: Dynamic, rest: Dynamic[]): void {
	if (actual === NO_EXCEPTION_SENTINEL) return;
	let error = rest[0];
	let message = rest[1];
	if (typeof error === "string") {
		message = error;
		error = undefined;
	}
	if (!error || hasMatchingError(actual, error)) {
		const details = message ? `: ${message}` : ".";
		const fnType = fnName === "doesNotReject" ? "rejection" : "exception";
		innerFail({
			actual,
			expected: error,
			operator: fnName,
			message: [`Got unwanted ${fnType}${details}\nActual message: "${actual?.message}"`],
			diff: opts?.diff,
		});
	}
	throw actual;
}

function internalMatch(opts: AssertOptions | undefined, string: Dynamic, regexp: Dynamic, message: Dynamic[], match: boolean): void {
	if (!(regexp instanceof RegExp)) throw invalidArgType("regexp", "RegExp", regexp);
	if (typeof string !== "string" || (regexp.exec(string) !== null) !== match) {
		const generatedMessage = message.length === 0;
		if (!message[0]) {
			message[0] =
				typeof string !== "string"
					? `The "string" argument must be of type string. Received type ${typeof string} (${inspect(string)})`
					: `${match ? "The input did not match the regular expression " : "The input was expected to not match the regular expression "}${inspect(regexp)}. Input:\n\n${inspect(string)}\n`;
		}
		innerFail({ actual: string, expected: regexp, message, operator: match ? "match" : "doesNotMatch", diff: opts?.diff, generatedMessage });
	}
}

function failImpl(opts: AssertOptions | undefined, args: Dynamic[]): never {
	let message = args[0];
	if (isError(message)) throw message;
	let internalMessage = false;
	if (message === undefined) {
		message = "Failed";
		internalMessage = true;
	}
	const err = new AssertionError({ operator: "fail", message, diff: opts?.diff });
	if (internalMessage) err.generatedMessage = true;
	throw err;
}

function ifErrorImpl(opts: AssertOptions | undefined, err: Dynamic): void {
	if (err !== null && err !== undefined) {
		let message = "ifError got unwanted exception: ";
		if (typeof err === "object" && typeof err.message === "string") {
			if (err.message.length === 0) message += getConstructorName(err) ?? "";
			else message += err.message;
		} else {
			message += inspect(err);
		}
		throw new AssertionError({ actual: err, expected: null, operator: "ifError", message, diff: opts?.diff });
	}
}

/** The assertion methods; `opts` is the `Assert` instance's options (undefined for the module functions). */
const impl = {
	ok(_opts: AssertOptions | undefined, args: Dynamic[]): void {
		innerOk(args);
	},
	fail: failImpl,
	equal(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (actual != expected && (!Number.isNaN(actual) || !Number.isNaN(expected))) {
			innerFail({ actual, expected, message, operator: "==", diff: opts?.diff });
		}
	},
	notEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (actual == expected || (Number.isNaN(actual) && Number.isNaN(expected))) {
			innerFail({ actual, expected, message, operator: "!=", diff: opts?.diff });
		}
	},
	deepEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (!isDeepEqual(actual, expected)) innerFail({ actual, expected, message, operator: "deepEqual", diff: opts?.diff });
	},
	notDeepEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (isDeepEqual(actual, expected)) innerFail({ actual, expected, message, operator: "notDeepEqual", diff: opts?.diff });
	},
	deepStrictEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (!isDeepStrictEqual(actual, expected, opts?.skipPrototype)) {
			innerFail({ actual, expected, message, operator: "deepStrictEqual", diff: opts?.diff });
		}
	},
	notDeepStrictEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (isDeepStrictEqual(actual, expected, opts?.skipPrototype)) {
			innerFail({ actual, expected, message, operator: "notDeepStrictEqual", diff: opts?.diff });
		}
	},
	strictEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (!Object.is(actual, expected)) innerFail({ actual, expected, message, operator: "strictEqual", diff: opts?.diff });
	},
	notStrictEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (Object.is(actual, expected)) innerFail({ actual, expected, message, operator: "notStrictEqual", diff: opts?.diff });
	},
	partialDeepStrictEqual(opts: AssertOptions | undefined, args: Dynamic[]): void {
		requireTwo(args);
		const [actual, expected, ...message] = args;
		if (!isPartialStrictEqual(actual, expected)) {
			innerFail({ actual, expected, message, operator: "partialDeepStrictEqual", diff: opts?.diff });
		}
	},
	match(opts: AssertOptions | undefined, args: Dynamic[]): void {
		const [string, regexp, ...message] = args;
		internalMatch(opts, string, regexp, message, true);
	},
	doesNotMatch(opts: AssertOptions | undefined, args: Dynamic[]): void {
		const [string, regexp, ...message] = args;
		internalMatch(opts, string, regexp, message, false);
	},
	throws(opts: AssertOptions | undefined, args: Dynamic[]): void {
		expectsError(opts, "throws", getActual(args[0]), args.slice(1));
	},
	async rejects(opts: AssertOptions | undefined, args: Dynamic[]): Promise<void> {
		expectsError(opts, "rejects", await waitForActual(args[0]), args.slice(1));
	},
	doesNotThrow(opts: AssertOptions | undefined, args: Dynamic[]): void {
		expectsNoError(opts, "doesNotThrow", getActual(args[0]), args.slice(1));
	},
	async doesNotReject(opts: AssertOptions | undefined, args: Dynamic[]): Promise<void> {
		expectsNoError(opts, "doesNotReject", await waitForActual(args[0]), args.slice(1));
	},
	ifError(opts: AssertOptions | undefined, args: Dynamic[]): void {
		ifErrorImpl(opts, args[0]);
	},
};

/** `new Assert(options)`: an assertion object with its own `diff`, `strict` and `skipPrototype` settings. */
export class Assert {
	AssertionError: typeof AssertionError;
	#options: AssertOptions;
	equal: (...args: Dynamic[]) => void;
	deepEqual: (...args: Dynamic[]) => void;
	notEqual: (...args: Dynamic[]) => void;
	notDeepEqual: (...args: Dynamic[]) => void;

	constructor(options?: AssertOptions) {
		const merged: AssertOptions = Object.assign(Object.create(null), { strict: true, skipPrototype: false }, options);
		if (merged.diff !== undefined) validateOneOf(merged.diff, "options.diff", ["simple", "full"]);
		this.AssertionError = AssertionError;
		this.#options = merged;
		const strict = merged.strict;
		this.equal = (...args: Dynamic[]) => (strict ? impl.strictEqual : impl.equal)(merged, args);
		this.deepEqual = (...args: Dynamic[]) => (strict ? impl.deepStrictEqual : impl.deepEqual)(merged, args);
		this.notEqual = (...args: Dynamic[]) => (strict ? impl.notStrictEqual : impl.notEqual)(merged, args);
		this.notDeepEqual = (...args: Dynamic[]) => (strict ? impl.notDeepStrictEqual : impl.notDeepEqual)(merged, args);
	}

	ok(...args: Dynamic[]): void {
		impl.ok(this.#options, args);
	}
	fail(...args: Dynamic[]): never {
		return impl.fail(this.#options, args);
	}
	deepStrictEqual(...args: Dynamic[]): void {
		impl.deepStrictEqual(this.#options, args);
	}
	notDeepStrictEqual(...args: Dynamic[]): void {
		impl.notDeepStrictEqual(this.#options, args);
	}
	strictEqual(...args: Dynamic[]): void {
		impl.strictEqual(this.#options, args);
	}
	notStrictEqual(...args: Dynamic[]): void {
		impl.notStrictEqual(this.#options, args);
	}
	partialDeepStrictEqual(...args: Dynamic[]): void {
		impl.partialDeepStrictEqual(this.#options, args);
	}
	match(...args: Dynamic[]): void {
		impl.match(this.#options, args);
	}
	doesNotMatch(...args: Dynamic[]): void {
		impl.doesNotMatch(this.#options, args);
	}
	throws(...args: Dynamic[]): void {
		impl.throws(this.#options, args);
	}
	rejects(...args: Dynamic[]): Promise<void> {
		return impl.rejects(this.#options, args);
	}
	doesNotThrow(...args: Dynamic[]): void {
		impl.doesNotThrow(this.#options, args);
	}
	doesNotReject(...args: Dynamic[]): Promise<void> {
		return impl.doesNotReject(this.#options, args);
	}
	ifError(...args: Dynamic[]): void {
		impl.ifError(this.#options, args);
	}
}

export function ok(...args: Dynamic[]): void {
	impl.ok(undefined, args);
}
export function fail(...args: Dynamic[]): never {
	return impl.fail(undefined, args);
}
export function equal(...args: Dynamic[]): void {
	impl.equal(undefined, args);
}
export function notEqual(...args: Dynamic[]): void {
	impl.notEqual(undefined, args);
}
export function deepEqual(...args: Dynamic[]): void {
	impl.deepEqual(undefined, args);
}
export function notDeepEqual(...args: Dynamic[]): void {
	impl.notDeepEqual(undefined, args);
}
export function deepStrictEqual(...args: Dynamic[]): void {
	impl.deepStrictEqual(undefined, args);
}
export function notDeepStrictEqual(...args: Dynamic[]): void {
	impl.notDeepStrictEqual(undefined, args);
}
export function strictEqual(...args: Dynamic[]): void {
	impl.strictEqual(undefined, args);
}
export function notStrictEqual(...args: Dynamic[]): void {
	impl.notStrictEqual(undefined, args);
}
export function partialDeepStrictEqual(...args: Dynamic[]): void {
	impl.partialDeepStrictEqual(undefined, args);
}
export function match(...args: Dynamic[]): void {
	impl.match(undefined, args);
}
export function doesNotMatch(...args: Dynamic[]): void {
	impl.doesNotMatch(undefined, args);
}
export function throws(...args: Dynamic[]): void {
	impl.throws(undefined, args);
}
export function rejects(...args: Dynamic[]): Promise<void> {
	return impl.rejects(undefined, args);
}
export function doesNotThrow(...args: Dynamic[]): void {
	impl.doesNotThrow(undefined, args);
}
export function doesNotReject(...args: Dynamic[]): Promise<void> {
	return impl.doesNotReject(undefined, args);
}
export function ifError(...args: Dynamic[]): void {
	impl.ifError(undefined, args);
}

const methods: { [name: string]: (...args: Dynamic[]) => unknown } = {
	ok,
	fail,
	equal,
	notEqual,
	deepEqual,
	notDeepEqual,
	deepStrictEqual,
	notDeepStrictEqual,
	strictEqual,
	notStrictEqual,
	partialDeepStrictEqual,
	match,
	doesNotMatch,
	throws,
	rejects,
	doesNotThrow,
	doesNotReject,
	ifError,
};

/** `assert(value, message?)`: `assert.ok`. */
function assert(...args: Dynamic[]): void {
	impl.ok(undefined, args);
}

/** `assert.strict(value, message?)`: the strict namespace, also callable as `ok`. */
export function strict(...args: Dynamic[]): void {
	impl.ok(undefined, args);
}

const assertNs: Dynamic = assert;
const strictNs: Dynamic = strict;
for (const name in methods) {
	assertNs[name] = methods[name];
	strictNs[name] = methods[name];
}
strictNs.equal = strictEqual;
strictNs.deepEqual = deepStrictEqual;
strictNs.notEqual = notStrictEqual;
strictNs.notDeepEqual = notDeepStrictEqual;
for (const ns of [assertNs, strictNs]) {
	ns.AssertionError = AssertionError;
	ns.Assert = Assert;
	ns.strict = strictNs;
}

export default assert;
