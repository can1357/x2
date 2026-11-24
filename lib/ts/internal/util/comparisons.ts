// internal:util/comparisons — Node's deep-equality algorithms (loose, strict, partial).
//
// Ported from Node.js lib/internal/util/comparisons.js.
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
// x2 value model: Node classifies objects by internal slots and
// `Object.prototype.toString` tags; here the runtime types are tested directly
// (Array/Map/Set/RegExp/Error, `Date` and typed arrays once the runtime has them).
// Prototype identity uses `Object.getPrototypeOf`, which is the class for class
// instances. Python values with no JS object model (`isForeignPython`: modules, tuples,
// bytes, ndarrays, …) are equal when Python's `bool(a == b)` says so (a numpy array of
// several elements raises `ValueError`), and in strict modes must also share their exact type.
// Identity memos are arrays because plain objects are not hashable keys.

import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import { isWeakMap, isWeakSet } from "internal:types";
import { isForeignPython } from "internal:util/inspect";
import {
	isAnyArrayBuffer,
	isBigIntObject,
	isBooleanObject,
	isBoxedPrimitive,
	isNumberObject,
	isPromise,
	isStringObject,
	isSymbolObject,
} from "node:util/types";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const kLoose = 0;
const kPartial = 1;
const kStrict = 2;
const kStrictWithoutPrototypes = 3;

const kNoIterator = 0;
const kIsArray = 1;
const kIsSet = 2;
const kIsMap = 3;

interface Memos {
	set: Dynamic[] | undefined;
	a: Dynamic;
	b: Dynamic;
	c: Dynamic;
	d: Dynamic;
	deep: boolean;
}

function isPlainObject(value: unknown): boolean {
	return builtins.isinstance(value, builtins.dict) && !Array.isArray(value);
}

function isError(value: unknown): boolean {
	return value instanceof Error || builtins.isinstance(value, builtins.BaseException);
}

function isDate(value: unknown): boolean {
	const DateCtor = (globalThis as Dynamic).Date;
	return typeof DateCtor === "function" && value instanceof DateCtor;
}

function isArrayBufferView(value: unknown): boolean {
	const AB = (globalThis as Dynamic).ArrayBuffer;
	return typeof AB === "function" && typeof AB.isView === "function" && AB.isView(value);
}

/** Own enumerable string keys; TS private fields (`#x`) and dunder attributes of class instances are not properties. */
function ownKeys(value: Dynamic): string[] {
	const keys = Object.keys(value);
	if (isPlainObject(value)) return keys;
	return keys.filter((k: string) => !k.startsWith("#") && !k.startsWith("__"));
}

function typedArrayTag(value: Dynamic): string {
	return String(builtins.type(value).__name__);
}

function areSimilarTypedArrays(a: Dynamic, b: Dynamic, loose: boolean): boolean {
	if (a.byteLength !== b.byteLength || a.length !== b.length) return false;
	for (let i = 0; i < a.length; i++) {
		if (loose ? a[i] != b[i] : !Object.is(a[i], b[i])) return false;
	}
	return true;
}

function innerDeepEqual(val1: Dynamic, val2: Dynamic, mode: number, memos: Memos | undefined): boolean {
	if (val1 === val2) return val1 !== 0 || Object.is(val1, val2) || mode === kLoose;
	if (mode !== kLoose) {
		if (typeof val1 === "number") return val1 !== val1 && val2 !== val2;
		if (typeof val2 !== "object" || typeof val1 !== "object" || val1 === null || val2 === null) return false;
	} else {
		if (val1 === null || typeof val1 !== "object") {
			return (val2 === null || typeof val2 !== "object") && (val1 == val2 || (val1 !== val1 && val2 !== val2));
		}
		if (val2 === null || typeof val2 !== "object") return false;
	}
	return objectComparisonStart(val1, val2, mode, memos);
}

function objectComparisonStart(val1: Dynamic, val2: Dynamic, mode: number, memos: Memos | undefined): boolean {
	if (mode === kStrict && Object.getPrototypeOf(val1) !== Object.getPrototypeOf(val2)) return false;

	if (isForeignPython(val1) || isForeignPython(val2)) {
		if (mode !== kLoose && builtins.type(val1) !== builtins.type(val2)) return false;
		return builtins.bool(operator.eq(val1, val2));
	}

	if (Array.isArray(val1)) {
		if (!Array.isArray(val2) || (val1.length !== val2.length && (mode !== kPartial || val1.length < val2.length))) return false;
		return keyCheck(val1, val2, mode, memos, kIsArray, []);
	}
	if (val1 instanceof Set) {
		if (!(val2 instanceof Set) || (val1.size !== val2.size && (mode !== kPartial || val1.size < val2.size))) return false;
		return keyCheck(val1, val2, mode, memos, kIsSet);
	}
	if (val1 instanceof Map) {
		if (!(val2 instanceof Map) || (val1.size !== val2.size && (mode !== kPartial || val1.size < val2.size))) return false;
		return keyCheck(val1, val2, mode, memos, kIsMap);
	}
	if (isArrayBufferView(val1)) {
		if (!isArrayBufferView(val2) || typedArrayTag(val1) !== typedArrayTag(val2)) return false;
		if (mode === kPartial && val1.length !== val2.length) return isPartialSequence(val1, val2);
		return areSimilarTypedArrays(val1, val2, mode === kLoose);
	}
	if (isDate(val1)) {
		if (!isDate(val2)) return false;
		const time1 = val1.getTime();
		const time2 = val2.getTime();
		if (time1 !== time2 && (time1 === time1 || time2 === time2)) return false;
	} else if (val1 instanceof RegExp) {
		if (!(val2 instanceof RegExp) || val1.source !== val2.source || val1.flags !== val2.flags) return false;
	} else if (isAnyArrayBuffer(val1)) {
		if (!isAnyArrayBuffer(val2) || val1[Symbol.toStringTag] !== val2[Symbol.toStringTag]) return false;
		const bytes1 = new Uint8Array(val1);
		const bytes2 = new Uint8Array(val2);
		if (mode !== kPartial || val1.byteLength === val2.byteLength) {
			if (!areSimilarTypedArrays(bytes1, bytes2, false)) return false;
		} else if (!isPartialSequence(bytes1, bytes2)) {
			return false;
		}
	} else if (
		Array.isArray(val2) || val2 instanceof Set || val2 instanceof Map || isDate(val2) || val2 instanceof RegExp ||
		isArrayBufferView(val2) || isAnyArrayBuffer(val2)
	) {
		return false;
	} else if (isError(val1)) {
		if (!isError(val2)) return false;
		for (const prop of ["message", "name", "cause", "errors"]) {
			if (mode === kPartial && (val2[prop] === undefined || (prop === "message" && val2[prop] === ""))) continue;
			if (!innerDeepEqual(val1[prop], val2[prop], mode, memos)) return false;
		}
		const hasOwnVal2Cause = Object.hasOwn(val2, "cause");
		if (hasOwnVal2Cause !== Object.hasOwn(val1, "cause") && (mode !== kPartial || hasOwnVal2Cause)) return false;
	} else if (isBoxedPrimitive(val1)) {
		if (!isEqualBoxedPrimitive(val1, val2)) return false;
	} else if (isBoxedPrimitive(val2) || isError(val2) || isWeakMap(val1) || isWeakSet(val1) || isPromise(val1)) {
		// Weak collections and promises have no comparable contents: only the identical one is equal.
		return false;
	}
	return keyCheck(val1, val2, mode, memos, kNoIterator);
}

/** Whether the elements of `b` occur in `a` in order (partial mode's typed arrays and buffers). */
function isPartialSequence(a: Dynamic, b: Dynamic): boolean {
	if (a.length < b.length) return false;
	let i = 0;
	for (let j = 0; j < b.length; j++) {
		while (!Object.is(a[i], b[j])) {
			i++;
			if (i > a.length - b.length + j) return false;
		}
		i++;
	}
	return true;
}

/** Boxed primitives of the same kind holding the same value. */
function isEqualBoxedPrimitive(val1: Dynamic, val2: Dynamic): boolean {
	if (isNumberObject(val1)) return isNumberObject(val2) && Object.is(Number.prototype.valueOf.call(val1), Number.prototype.valueOf.call(val2));
	if (isStringObject(val1)) return isStringObject(val2) && String.prototype.valueOf.call(val1) === String.prototype.valueOf.call(val2);
	if (isBooleanObject(val1)) return isBooleanObject(val2) && Boolean.prototype.valueOf.call(val1) === Boolean.prototype.valueOf.call(val2);
	if (isBigIntObject(val1)) return isBigIntObject(val2) && BigInt.prototype.valueOf.call(val1) === BigInt.prototype.valueOf.call(val2);
	return isSymbolObject(val2) && Symbol.prototype.valueOf.call(val1) === Symbol.prototype.valueOf.call(val2);
}

function keyCheck(val1: Dynamic, val2: Dynamic, mode: number, memos: Memos | undefined, iterationType: number, arrayKeys2?: string[]): boolean {
	const isArrayLikeObject = arrayKeys2 !== undefined;
	let keys2 = arrayKeys2 ?? ownKeys(val2);
	let keys1: string[] | undefined;
	if (!isArrayLikeObject) {
		if (mode !== kPartial) {
			keys1 = ownKeys(val1);
			if (keys2.length !== keys1.length) return false;
		}
	} else {
		keys2 = [];
	}
	if (keys2.length === 0 && (iterationType === kNoIterator || (iterationType === kIsArray && val2.length === 0) || val2.size === 0)) {
		return true;
	}
	return handleCycles(val1, val2, mode, keys1, keys2, memos, iterationType);
}

function handleCycles(val1: Dynamic, val2: Dynamic, mode: number, keys1: string[] | undefined, keys2: string[], memos: Memos | undefined, iterationType: number): boolean {
	if (memos === undefined) {
		const fresh: Memos = { set: undefined, a: val1, b: val2, c: undefined, d: undefined, deep: false };
		return objEquiv(val1, val2, mode, keys1, keys2, fresh, iterationType);
	}
	if (memos.set === undefined) {
		if (memos.deep === false) {
			if (memos.a === val1) return memos.b === val2;
			if (memos.b === val2) return false;
			memos.c = val1;
			memos.d = val2;
			memos.deep = true;
			const result = objEquiv(val1, val2, mode, keys1, keys2, memos, iterationType);
			memos.deep = false;
			if (memos.set !== undefined) {
				removeIdentity(memos.set, memos.c);
				removeIdentity(memos.set, memos.d);
			}
			return result;
		}
		memos.set = [];
		for (const v of [memos.a, memos.b, memos.c, memos.d]) {
			if (memos.set.indexOf(v) === -1) memos.set.push(v);
		}
	}
	const set = memos.set;
	const has1 = set.indexOf(val1) !== -1;
	const has2 = set.indexOf(val2) !== -1;
	if (has1 || has2) return has1 && has2;
	set.push(val1);
	if (val2 !== val1) set.push(val2);
	const areEq = objEquiv(val1, val2, mode, keys1, keys2, memos, iterationType);
	removeIdentity(set, val1);
	removeIdentity(set, val2);
	return areEq;
}

function removeIdentity(list: Dynamic[], value: Dynamic): void {
	const at = list.indexOf(value);
	if (at !== -1) list.splice(at, 1);
}

function findLooseMatchingPrimitives(prim: Dynamic): Dynamic {
	switch (typeof prim) {
		case "undefined":
			return null;
		case "object":
			return undefined;
		case "symbol":
			return false;
		case "string":
			prim = +prim;
		// falls through
		case "number":
			if (prim !== prim) return false;
	}
	return true;
}

function setMightHaveLoosePrim(a: Dynamic, b: Dynamic, prim: Dynamic): boolean {
	const altValue = findLooseMatchingPrimitives(prim);
	if (altValue != null) return altValue;
	return !b.has(altValue) && a.has(altValue);
}

function mapMightHaveLoosePrim(a: Dynamic, b: Dynamic, prim: Dynamic, item2: Dynamic, memo: Memos | undefined): boolean {
	const altValue = findLooseMatchingPrimitives(prim);
	if (altValue != null) return altValue;
	const item1 = a.get(altValue);
	if ((item1 === undefined && !a.has(altValue)) || !innerDeepEqual(item1, item2, kLoose, memo)) return false;
	return !b.has(altValue) && innerDeepEqual(item1, item2, kLoose, memo);
}

function arrayHasEqualElement(array: Dynamic[], val1: Dynamic, mode: number, memo: Memos | undefined, comparator: Comparator, start: number, end: number): boolean {
	for (let i = end - 1; i >= start; i--) {
		if (comparator(val1, array[i], mode, memo)) {
			array[i] = array[end];
			return true;
		}
	}
	return false;
}

type Comparator = (a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined) => boolean;

function partialObjectSetEquiv(array: Dynamic[], a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let aPos = 0;
	let direction = 1;
	let start = 0;
	let end = array.length - 1;
	for (const val1 of a) {
		aPos++;
		if (!b.has(val1)) {
			let innerStart = start;
			if (direction === 1) {
				if (innerDeepEqual(val1, array[start], mode, memo)) {
					if (start === end) return true;
					start += 1;
					continue;
				}
				if (start === end) continue;
				direction = -1;
				innerStart += 1;
			}
			let matched = true;
			if (!innerDeepEqual(val1, array[end], mode, memo)) {
				direction = 1;
				matched = arrayHasEqualElement(array, val1, mode, memo, innerDeepEqual, innerStart, end);
			}
			if (matched) {
				if (start === end) return true;
				end -= 1;
			}
		}
		if (a.size - aPos <= end - start) return false;
	}
	return false;
}

function setObjectEquiv(array: Dynamic[], a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let direction = 1;
	let start = 0;
	let end = array.length - 1;
	const comparator: Comparator = mode !== kLoose ? objectComparisonStart : innerDeepEqual;
	const extraChecks = mode === kLoose || array.length !== a.size;
	for (const val1 of a) {
		if (extraChecks) {
			if (typeof val1 === "object") {
				if (b.has(val1)) continue;
			} else if (b.has(val1)) {
				continue;
			} else if (mode !== kLoose) {
				return false;
			}
		}
		let innerStart = start;
		if (direction === 1) {
			if (comparator(val1, array[start], mode, memo)) {
				start += 1;
				continue;
			}
			if (start === end) return false;
			direction = -1;
			innerStart += 1;
		}
		if (!comparator(val1, array[end], mode, memo)) {
			direction = 1;
			if (!arrayHasEqualElement(array, val1, mode, memo, comparator, innerStart, end)) return false;
		}
		end -= 1;
	}
	return true;
}

function compareSmallSets(a: Dynamic, b: Dynamic, val: Dynamic, bValues: Dynamic[], bNext: number, mode: number, memo: Memos | undefined): boolean {
	const aValues = [...a];
	const firstA = aValues[0];
	const first = innerDeepEqual(firstA, val, mode, memo);
	if (first) {
		if (b.size === 1) return true;
		const secondA = aValues[1];
		return b.has(secondA) || innerDeepEqual(secondA, bValues[bNext], mode, memo);
	}
	return a.size !== 1 && innerDeepEqual(aValues[1], val, mode, memo) && (b.size === 1 || b.has(firstA) || innerDeepEqual(firstA, bValues[bNext], mode, memo));
}

function setEquiv(a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let array: Dynamic[] | undefined;
	const bValues = [...b];
	for (let i = 0; i < bValues.length; i++) {
		const val = bValues[i];
		if (!a.has(val)) {
			if ((typeof val !== "object" || val === null) && (mode !== kLoose || !setMightHaveLoosePrim(a, b, val))) return false;
			if (array === undefined) {
				if (a.size < 3) return compareSmallSets(a, b, val, bValues, i + 1, mode, memo);
				array = [];
			}
			array.push(val);
		}
	}
	if (array === undefined) return true;
	if (mode === kPartial) return partialObjectSetEquiv(array, a, b, mode, memo);
	return setObjectEquiv(array, a, b, mode, memo);
}

function arrayHasEqualMapElement(array: Dynamic[], key1: Dynamic, item1: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined, comparator: Comparator, start: number, end: number): boolean {
	for (let i = end - 1; i >= start; i--) {
		const key2 = array[i];
		if (comparator(key1, key2, mode, memo) && innerDeepEqual(item1, b.get(key2), mode, memo)) {
			array[i] = array[end];
			return true;
		}
	}
	return false;
}

function partialObjectMapEquiv(array: Dynamic[], a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let aPos = 0;
	let direction = 1;
	let start = 0;
	let end = array.length - 1;
	for (const entry of a) {
		const key1 = entry[0];
		const item1 = entry[1];
		aPos++;
		if (typeof key1 === "object" && key1 !== null) {
			let innerStart = start;
			if (direction === 1) {
				const key2 = array[start];
				if (objectComparisonStart(key1, key2, mode, memo) && innerDeepEqual(item1, b.get(key2), mode, memo)) {
					if (start === end) return true;
					start += 1;
					continue;
				}
				if (start === end) continue;
				direction = -1;
				innerStart += 1;
			}
			let matched = true;
			const key2 = array[end];
			if (!objectComparisonStart(key1, key2, mode, memo) || !innerDeepEqual(item1, b.get(key2), mode, memo)) {
				direction = 1;
				matched = arrayHasEqualMapElement(array, key1, item1, b, mode, memo, objectComparisonStart, innerStart, end);
			}
			if (matched) {
				if (start === end) return true;
				end -= 1;
			}
		}
		if (a.size - aPos <= end - start) return false;
	}
	return false;
}

function mapObjectEquiv(array: Dynamic[], a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let direction = 1;
	let start = 0;
	let end = array.length - 1;
	const comparator: Comparator = mode !== kLoose ? objectComparisonStart : innerDeepEqual;
	const extraChecks = mode === kLoose || array.length !== a.size;
	for (const entry of a) {
		const key1 = entry[0];
		const item1 = entry[1];
		if (extraChecks && (typeof key1 !== "object" || key1 === null)) {
			if (b.has(key1)) {
				if (mode !== kLoose || innerDeepEqual(item1, b.get(key1), mode, memo)) continue;
			} else if (mode !== kLoose) {
				return false;
			}
		}
		let innerStart = start;
		if (direction === 1) {
			const key2 = array[start];
			if (comparator(key1, key2, mode, memo) && innerDeepEqual(item1, b.get(key2), mode, memo)) {
				start += 1;
				continue;
			}
			if (start === end) return false;
			direction = -1;
			innerStart += 1;
		}
		const key2 = array[end];
		if (!comparator(key1, key2, mode, memo) || !innerDeepEqual(item1, b.get(key2), mode, memo)) {
			direction = 1;
			if (!arrayHasEqualMapElement(array, key1, item1, b, mode, memo, comparator, innerStart, end)) return false;
		}
		end -= 1;
	}
	return true;
}

function mapEquiv(a: Dynamic, b: Dynamic, mode: number, memo: Memos | undefined): boolean {
	let array: Dynamic[] | undefined;
	for (const entry of b) {
		const key2 = entry[0];
		const item2 = entry[1];
		if (typeof key2 === "object" && key2 !== null) {
			if (array === undefined) {
				if (a.size === 1) {
					const first = [...a][0];
					return innerDeepEqual(first[0], key2, mode, memo) && innerDeepEqual(first[1], item2, mode, memo);
				}
				array = [];
			}
			array.push(key2);
		} else {
			const item1 = a.get(key2);
			if ((item1 === undefined && !a.has(key2)) || !innerDeepEqual(item1, item2, mode, memo)) {
				if (mode !== kLoose) return false;
				if (!mapMightHaveLoosePrim(a, b, key2, item2, memo)) return false;
				if (array === undefined) array = [];
				array.push(key2);
			}
		}
	}
	if (array === undefined) return true;
	if (mode === kPartial) return partialObjectMapEquiv(array, a, b, mode, memo);
	return mapObjectEquiv(array, a, b, mode, memo);
}

function partialArrayEquiv(a: Dynamic[], b: Dynamic[], mode: number, memos: Memos | undefined): boolean {
	let aPos = 0;
	for (let i = 0; i < b.length; i++) {
		while (!innerDeepEqual(a[aPos], b[i], mode, memos)) {
			aPos++;
			if (aPos > a.length - b.length + i) return false;
		}
		aPos++;
	}
	return true;
}

function objEquiv(a: Dynamic, b: Dynamic, mode: number, keys1: string[] | undefined, keys2: string[], memos: Memos | undefined, iterationType: number): boolean {
	if (keys2.length > 0) {
		let i = 0;
		if (keys1 !== undefined) {
			for (; i < keys2.length; i++) {
				const key = keys2[i];
				if (keys1[i] !== key) break;
				if (!innerDeepEqual(a[key], b[key], mode, memos)) return false;
			}
		}
		for (; i < keys2.length; i++) {
			const key = keys2[i];
			if (!Object.hasOwn(a, key)) return false;
			if (!innerDeepEqual(a[key], b[key], mode, memos)) return false;
		}
	}
	if (iterationType === kIsArray) {
		if (mode === kPartial) return partialArrayEquiv(a, b, mode, memos);
		for (let i = 0; i < a.length; i++) {
			if (b[i] === undefined) {
				if (a[i] !== undefined && (mode !== kLoose || a[i] !== null)) return false;
			} else if ((a[i] === undefined || !innerDeepEqual(a[i], b[i], mode, memos)) && (mode !== kLoose || b[i] !== null)) {
				return false;
			}
		}
	} else if (iterationType === kIsSet) {
		if (!setEquiv(a, b, mode, memos)) return false;
	} else if (iterationType === kIsMap) {
		if (!mapEquiv(a, b, mode, memos)) return false;
	}
	return true;
}

/** `assert.deepEqual` semantics. */
export function isDeepEqual(val1: unknown, val2: unknown): boolean {
	return innerDeepEqual(val1, val2, kLoose, undefined);
}

/** `assert.deepStrictEqual` / `util.isDeepStrictEqual` semantics; `skipPrototype` ignores prototypes. */
export function isDeepStrictEqual(val1: unknown, val2: unknown, skipPrototype?: boolean): boolean {
	return innerDeepEqual(val1, val2, skipPrototype ? kStrictWithoutPrototypes : kStrict, undefined);
}

/** `assert.partialDeepStrictEqual` semantics. */
export function isPartialStrictEqual(val1: unknown, val2: unknown): boolean {
	return innerDeepEqual(val1, val2, kPartial, undefined);
}

export default { isDeepEqual, isDeepStrictEqual, isPartialStrictEqual };
