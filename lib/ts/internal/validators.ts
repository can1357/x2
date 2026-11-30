// internal:validators — argument validation with Node's exact error codes and messages.
//
// Ported from Node.js lib/internal/validators.js.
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

import { invalidArgType, invalidArgValue, outOfRange } from "internal:errors";
import { NumberIsInteger } from "internal:primordials";

export function isInt32(value: unknown): boolean {
	return value === ((value as number) | 0);
}

export function isUint32(value: unknown): boolean {
	return value === (value as number) >>> 0;
}

/** Integer in `[min, max]` (safe-integer range by default). */
export function validateInteger(value: unknown, name: string, min = Number.MIN_SAFE_INTEGER, max = Number.MAX_SAFE_INTEGER): void {
	if (typeof value !== "number") throw invalidArgType(name, "number", value);
	if (!NumberIsInteger(value)) throw outOfRange(name, "an integer", value);
	if (value < min || value > max) throw outOfRange(name, `>= ${min} && <= ${max}`, value);
}

export function validateInt32(value: unknown, name: string, min = -2147483648, max = 2147483647): void {
	if (typeof value !== "number") throw invalidArgType(name, "number", value);
	if (!NumberIsInteger(value)) throw outOfRange(name, "an integer", value);
	if (value < min || value > max) throw outOfRange(name, `>= ${min} && <= ${max}`, value);
}

export function validateUint32(value: unknown, name: string, positive = false): void {
	if (typeof value !== "number") throw invalidArgType(name, "number", value);
	if (!NumberIsInteger(value)) throw outOfRange(name, "an integer", value);
	const min = positive ? 1 : 0;
	const max = 4294967295;
	if (value < min || value > max) throw outOfRange(name, `>= ${min} && <= ${max}`, value);
}

export function validateString(value: unknown, name: string): asserts value is string {
	if (typeof value !== "string") throw invalidArgType(name, "string", value);
}

export function validateNumber(value: unknown, name: string, min?: number | null, max?: number | null): void {
	if (typeof value !== "number") throw invalidArgType(name, "number", value);
	if ((min != null && value < min) || (max != null && value > max) || ((min != null || max != null) && Number.isNaN(value))) {
		throw outOfRange(
			name,
			`${min != null ? `>= ${min}` : ""}${min != null && max != null ? " && " : ""}${max != null ? `<= ${max}` : ""}`,
			value,
		);
	}
}

export function validateOneOf(value: unknown, name: string, oneOf: unknown[]): void {
	if (!oneOf.includes(value)) {
		const allowed = oneOf.map((v) => (typeof v === "string" ? `'${v}'` : String(v))).join(", ");
		throw invalidArgValue(name, value, `must be one of: ${allowed}`);
	}
}

export function validateBoolean(value: unknown, name: string): asserts value is boolean {
	if (typeof value !== "boolean") throw invalidArgType(name, "boolean", value);
}

export const kValidateObjectNone = 0;
export const kValidateObjectAllowNullable = 1;
export const kValidateObjectAllowArray = 2;
export const kValidateObjectAllowFunction = 4;
export const kValidateObjectAllowObjects = kValidateObjectAllowArray | kValidateObjectAllowFunction;
export const kValidateObjectAllowObjectsAndNull = kValidateObjectAllowNullable | kValidateObjectAllowArray | kValidateObjectAllowFunction;

/** Object check; `options` is a bit set of `kValidateObjectAllow*`. */
export function validateObject(value: unknown, name: string, options = kValidateObjectNone): void {
	if (options === kValidateObjectNone) {
		if (value === null || Array.isArray(value) || typeof value !== "object") throw invalidArgType(name, "Object", value);
		return;
	}
	if ((kValidateObjectAllowNullable & options) === 0 && value === null) throw invalidArgType(name, "Object", value);
	if ((kValidateObjectAllowArray & options) === 0 && Array.isArray(value)) throw invalidArgType(name, "Object", value);
	const throwOnFunction = (kValidateObjectAllowFunction & options) === 0;
	const typeofValue = typeof value;
	if (typeofValue !== "object" && (throwOnFunction || typeofValue !== "function")) throw invalidArgType(name, "Object", value);
}

export function validateDictionary(value: unknown, name: string): void {
	if (value != null && typeof value !== "object" && typeof value !== "function") throw invalidArgType(name, "a dictionary", value);
}

export function validateArray(value: unknown, name: string, minLength = 0): void {
	if (!Array.isArray(value)) throw invalidArgType(name, "Array", value);
	if (value.length < minLength) throw invalidArgValue(name, value, `must have a length of at least ${minLength}`);
}

export function validateStringArray(value: unknown, name: string): void {
	validateArray(value, name);
	const array = value as unknown[];
	for (let i = 0; i < array.length; ++i) {
		if (typeof array[i] !== "string") throw invalidArgType(`${name}[${i}]`, "string", array[i]);
	}
}

/** Duck-typed like Node: `undefined`, or an object with an `aborted` property. */
export function validateAbortSignal(signal: unknown, name: string): void {
	if (signal !== undefined && (signal === null || typeof signal !== "object" || !("aborted" in signal))) {
		throw invalidArgType(name, "AbortSignal", signal);
	}
}

export function validateFunction(value: unknown, name: string): void {
	if (typeof value !== "function") throw invalidArgType(name, "Function", value);
}

export function validateUndefined(value: unknown, name: string): void {
	if (value !== undefined) throw invalidArgType(name, "undefined", value);
}

export function validateUnion(value: unknown, name: string, union: unknown[]): void {
	if (!union.includes(value)) throw invalidArgType(name, `('${union.join("|")}')`, value);
}

export default {
	isInt32,
	isUint32,
	validateInteger,
	validateInt32,
	validateUint32,
	validateString,
	validateNumber,
	validateOneOf,
	validateBoolean,
	kValidateObjectNone,
	kValidateObjectAllowNullable,
	kValidateObjectAllowArray,
	kValidateObjectAllowFunction,
	kValidateObjectAllowObjects,
	kValidateObjectAllowObjectsAndNull,
	validateObject,
	validateDictionary,
	validateArray,
	validateStringArray,
	validateAbortSignal,
	validateFunction,
	validateUndefined,
	validateUnion,
};
