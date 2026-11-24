// internal:es-builtins — self-hosted ECMAScript built-ins (ECMA-262, 2025 edition).
//
// The native `Array.prototype` methods handle arrays (exact lists) whose species is the
// default; every other receiver (array-likes, strings, proxies, arrays whose `constructor`
// or `Array[Symbol.species]` was changed) runs the spec algorithm here, called by the native
// with the receiver first. `Object.groupBy` and `Array.fromAsync` are only here. The
// algorithms read the built-ins they use once, at load, so user patches of `Reflect` or
// `Object` cannot change them.

/** Any ECMAScript value: these are the spec algorithms over arbitrary receivers and arguments. */
type Dynamic = any;

const MAX_SAFE_INTEGER = 9007199254740991;
const MAX_ARRAY_LENGTH = 4294967295;

const ReflectDefineProperty = Reflect.defineProperty;
const ReflectDeleteProperty = Reflect.deleteProperty;
const ReflectSet = Reflect.set;
const ReflectConstruct = Reflect.construct;
const ObjectGetPrototypeOf = Object.getPrototypeOf;
const ObjectCreate = Object.create;
const ArrayIsArray = Array.isArray;
const MathTrunc = Math.trunc;
const MathMin = Math.min;
const MathMax = Math.max;
const SymbolIterator = Symbol.iterator;
const SymbolAsyncIterator = Symbol.asyncIterator;
const SymbolSpecies = Symbol.species;
const SymbolIsConcatSpreadable = Symbol.isConcatSpreadable;
const IntrinsicArray = Array;

function isObject(value: Dynamic): boolean {
    return (typeof value === "object" && value !== null) || typeof value === "function";
}

function describe(value: Dynamic): string {
    if (typeof value === "string") return JSON.stringify(value);
    if (typeof value === "symbol") return value.toString();
    if (typeof value === "function") return "function";
    if (isObject(value)) return "object";
    return `${value}`;
}

/** `RequireObjectCoercible(this)` for `Array.prototype.<method>`. */
function receiver(value: Dynamic, method: string): Dynamic {
    if (value === null || value === undefined) {
        throw new TypeError(`Array.prototype.${method} requires that |this| not be null or undefined`);
    }
    return value;
}

function toIntegerOrInfinity(value: Dynamic): number {
    const number = +value;
    if (number !== number || number === 0) return 0;
    return MathTrunc(number);
}

function toLength(value: Dynamic): number {
    const length = toIntegerOrInfinity(value);
    return length <= 0 ? 0 : MathMin(length, MAX_SAFE_INTEGER);
}

/** `LengthOfArrayLike`. */
function lengthOf(O: Dynamic): number {
    return toLength(O.length);
}

/** A relative index (`slice`, `fill`, …) clamped to `[0, length]`. */
function relativeIndex(value: Dynamic, length: number, absent: number): number {
    if (value === undefined) return absent;
    const relative = toIntegerOrInfinity(value);
    return relative < 0 ? MathMax(length + relative, 0) : MathMin(relative, length);
}

function requireCallable(value: Dynamic): Dynamic {
    if (typeof value !== "function") throw new TypeError(`${describe(value)} is not a function`);
    return value;
}

function isConstructor(value: Dynamic): boolean {
    if (typeof value !== "function") return false;
    try {
        ReflectConstruct(String, [], value);
        return true;
    } catch {
        return false;
    }
}

function isStringIndex(O: string, key: Dynamic): boolean {
    const text = typeof key === "number" ? key : `${key}`;
    const index = +text;
    return `${index}` === `${text}` && index >= 0 && MathTrunc(index) === index && index < O.length;
}

/** `HasProperty(O, key)`; a primitive receiver is its wrapper object. */
function has(O: Dynamic, key: Dynamic): boolean {
    if (isObject(O)) return key in O;
    if (typeof O === "string" && isStringIndex(O, key)) return true;
    return key in ObjectGetPrototypeOf(O);
}

/** `Set(O, key, value, true)`. */
function put(O: Dynamic, key: Dynamic, value: Dynamic): void {
    if (isObject(O)) {
        if (!ReflectSet(O, key, value)) {
            throw new TypeError(`Cannot assign to read only property '${String(key)}' of object`);
        }
        return;
    }
    if (typeof O === "string" && (key === "length" || isStringIndex(O, key))) {
        throw new TypeError(`Cannot assign to read only property '${String(key)}' of string '${O}'`);
    }
}

/** `DeletePropertyOrThrow(O, key)`. */
function remove(O: Dynamic, key: Dynamic): void {
    if (isObject(O)) {
        if (!ReflectDeleteProperty(O, key)) {
            throw new TypeError(`Unable to delete property '${String(key)}'`);
        }
        return;
    }
    if (typeof O === "string" && (key === "length" || isStringIndex(O, key))) {
        throw new TypeError(`Unable to delete property '${String(key)}'`);
    }
}

/** `CreateDataPropertyOrThrow(O, key, value)`. */
function createDataProperty(O: Dynamic, key: Dynamic, value: Dynamic): void {
    if (!ReflectDefineProperty(O, key, { value, writable: true, enumerable: true, configurable: true })) {
        throw new TypeError(`Cannot define property ${String(key)}`);
    }
}

/** `ArrayCreate(length)`. */
function arrayCreate(length: number): Dynamic[] {
    if (length > MAX_ARRAY_LENGTH) {
        throw new RangeError("Array length must be a positive integer of safe magnitude.");
    }
    return new IntrinsicArray(length);
}

/** Whether the constructor `C` is a class extending `Array` (through its constructor chain). */
function extendsArray(C: Dynamic): boolean {
    for (let parent = ObjectGetPrototypeOf(C); parent !== null && parent !== undefined; parent = ObjectGetPrototypeOf(parent)) {
        if (parent === IntrinsicArray) return true;
    }
    return false;
}

/** `ArraySpeciesCreate(original, length)`. */
function arraySpeciesCreate(original: Dynamic, length: number): Dynamic {
    if (!ArrayIsArray(original)) return arrayCreate(length);
    let C = original.constructor;
    if (isObject(C)) {
        const species = C[SymbolSpecies];
        // `Array[Symbol.species]` is a getter answering its receiver: a class extending
        // `Array` that does not override it is its own species.
        C = species === undefined && C !== IntrinsicArray && extendsArray(C) ? C : species;
        if (C === null) C = undefined;
    }
    if (C === undefined || C === IntrinsicArray) return arrayCreate(length);
    if (!isConstructor(C)) throw new TypeError("object.constructor[Symbol.species] is not a constructor");
    return new C(length);
}

function sortCompare(comparator: Dynamic, x: Dynamic, y: Dynamic): number {
    if (x === undefined) return y === undefined ? 0 : 1;
    if (y === undefined) return -1;
    if (comparator !== undefined) {
        const v = +comparator(x, y);
        return v !== v ? 0 : v;
    }
    const xs = `${x}`;
    const ys = `${y}`;
    return xs < ys ? -1 : ys < xs ? 1 : 0;
}

/** A stable merge sort of `items` by `SortCompare`. */
function mergeSort(items: Dynamic[], comparator: Dynamic): Dynamic[] {
    const length = items.length;
    let source = items;
    let target = new IntrinsicArray(length);
    for (let width = 1; width < length; width *= 2) {
        for (let lo = 0; lo < length; lo += 2 * width) {
            const mid = MathMin(lo + width, length);
            const hi = MathMin(lo + 2 * width, length);
            let i = lo;
            let j = mid;
            let k = lo;
            while (i < mid && j < hi) {
                if (sortCompare(comparator, source[i], source[j]) <= 0) target[k++] = source[i++];
                else target[k++] = source[j++];
            }
            while (i < mid) target[k++] = source[i++];
            while (j < hi) target[k++] = source[j++];
        }
        const swap = source;
        source = target;
        target = swap;
    }
    return source;
}

/** `SortIndexedProperties`: the present (or, when `holes`, all) values sorted. */
function sortIndexed(O: Dynamic, length: number, comparator: Dynamic, holes: boolean): Dynamic[] {
    const items = [];
    for (let k = 0; k < length; k++) {
        if (holes || has(O, k)) items.push(O[k]);
    }
    return mergeSort(items, comparator);
}

function flattenInto(target: Dynamic, source: Dynamic, sourceLength: number, start: number, depth: number, mapper?: Dynamic, thisArg?: Dynamic): number {
    let targetIndex = start;
    for (let sourceIndex = 0; sourceIndex < sourceLength; sourceIndex++) {
        if (!has(source, sourceIndex)) continue;
        let element = source[sourceIndex];
        if (mapper !== undefined) element = mapper.call(thisArg, element, sourceIndex, source);
        if (depth > 0 && ArrayIsArray(element)) {
            targetIndex = flattenInto(target, element, lengthOf(element), targetIndex, depth - 1);
        } else {
            if (targetIndex >= MAX_SAFE_INTEGER) throw new TypeError("Array too large");
            createDataProperty(target, targetIndex, element);
            targetIndex++;
        }
    }
    return targetIndex;
}

function isConcatSpreadable(O: Dynamic): boolean {
    if (!isObject(O)) return false;
    const spreadable = O[SymbolIsConcatSpreadable];
    if (spreadable !== undefined) return !!spreadable;
    return ArrayIsArray(O);
}

// ---------------------------------------------------------------------------------------
// Array.prototype (generic receivers).
// ---------------------------------------------------------------------------------------

export function at(O: Dynamic, index: Dynamic): Dynamic {
    receiver(O, "at");
    const length = lengthOf(O);
    const relative = toIntegerOrInfinity(index);
    const k = relative >= 0 ? relative : length + relative;
    return k < 0 || k >= length ? undefined : O[k];
}

export function concat(O: Dynamic, ...items: Dynamic[]): Dynamic {
    receiver(O, "concat");
    const A = arraySpeciesCreate(O, 0);
    let n = 0;
    for (let index = -1; index < items.length; index++) {
        const E = index < 0 ? O : items[index];
        if (isConcatSpreadable(E)) {
            const length = lengthOf(E);
            if (n + length > MAX_SAFE_INTEGER) throw new TypeError("Array too large");
            for (let k = 0; k < length; k++, n++) {
                if (has(E, k)) createDataProperty(A, n, E[k]);
            }
        } else {
            if (n >= MAX_SAFE_INTEGER) throw new TypeError("Array too large");
            createDataProperty(A, n, E);
            n++;
        }
    }
    put(A, "length", n);
    return A;
}

export function copyWithin(O: Dynamic, target: Dynamic, start: Dynamic, end: Dynamic): Dynamic {
    receiver(O, "copyWithin");
    const length = lengthOf(O);
    let to = relativeIndex(target, length, 0);
    let from = relativeIndex(start, length, 0);
    const final = relativeIndex(end, length, length);
    let count = MathMin(final - from, length - to);
    let direction = 1;
    if (from < to && to < from + count) {
        direction = -1;
        from += count - 1;
        to += count - 1;
    }
    while (count > 0) {
        if (has(O, from)) put(O, to, O[from]);
        else remove(O, to);
        from += direction;
        to += direction;
        count--;
    }
    return O;
}

export function every(O: Dynamic, callback: Dynamic, thisArg: Dynamic): boolean {
    receiver(O, "every");
    const length = lengthOf(O);
    requireCallable(callback);
    for (let k = 0; k < length; k++) {
        if (has(O, k) && !callback.call(thisArg, O[k], k, O)) return false;
    }
    return true;
}

export function fill(O: Dynamic, value: Dynamic, start: Dynamic, end: Dynamic): Dynamic {
    receiver(O, "fill");
    const length = lengthOf(O);
    const final = relativeIndex(end === undefined ? undefined : end, length, length);
    for (let k = relativeIndex(start, length, 0); k < final; k++) put(O, k, value);
    return O;
}

export function filter(O: Dynamic, callback: Dynamic, thisArg: Dynamic): Dynamic {
    receiver(O, "filter");
    const length = lengthOf(O);
    requireCallable(callback);
    const A = arraySpeciesCreate(O, 0);
    let to = 0;
    for (let k = 0; k < length; k++) {
        if (!has(O, k)) continue;
        const value = O[k];
        if (callback.call(thisArg, value, k, O)) createDataProperty(A, to++, value);
    }
    return A;
}

function findFrom(O: Dynamic, method: string, callback: Dynamic, thisArg: Dynamic, last: boolean): [number, Dynamic] {
    receiver(O, method);
    const length = lengthOf(O);
    requireCallable(callback);
    for (let step = 0; step < length; step++) {
        const k = last ? length - 1 - step : step;
        const value = O[k];
        if (callback.call(thisArg, value, k, O)) return [k, value];
    }
    return [-1, undefined];
}

export function find(O: Dynamic, callback: Dynamic, thisArg: Dynamic): Dynamic {
    return findFrom(O, "find", callback, thisArg, false)[1];
}

export function findIndex(O: Dynamic, callback: Dynamic, thisArg: Dynamic): number {
    return findFrom(O, "findIndex", callback, thisArg, false)[0];
}

export function findLast(O: Dynamic, callback: Dynamic, thisArg: Dynamic): Dynamic {
    return findFrom(O, "findLast", callback, thisArg, true)[1];
}

export function findLastIndex(O: Dynamic, callback: Dynamic, thisArg: Dynamic): number {
    return findFrom(O, "findLastIndex", callback, thisArg, true)[0];
}

export function flat(O: Dynamic, depth: Dynamic): Dynamic {
    receiver(O, "flat");
    const length = lengthOf(O);
    let depthNumber = 1;
    if (depth !== undefined) {
        depthNumber = toIntegerOrInfinity(depth);
        if (depthNumber < 0) depthNumber = 0;
    }
    const A = arraySpeciesCreate(O, 0);
    flattenInto(A, O, length, 0, depthNumber);
    return A;
}

export function flatMap(O: Dynamic, mapper: Dynamic, thisArg: Dynamic): Dynamic {
    receiver(O, "flatMap");
    const length = lengthOf(O);
    requireCallable(mapper);
    const A = arraySpeciesCreate(O, 0);
    flattenInto(A, O, length, 0, 1, mapper, thisArg);
    return A;
}

export function forEach(O: Dynamic, callback: Dynamic, thisArg: Dynamic): undefined {
    receiver(O, "forEach");
    const length = lengthOf(O);
    requireCallable(callback);
    for (let k = 0; k < length; k++) {
        if (has(O, k)) callback.call(thisArg, O[k], k, O);
    }
    return undefined;
}

export function includes(O: Dynamic, search: Dynamic, fromIndex: Dynamic): boolean {
    receiver(O, "includes");
    const length = lengthOf(O);
    if (length === 0) return false;
    let n = toIntegerOrInfinity(fromIndex);
    if (n === Infinity) return false;
    if (n === -Infinity) n = 0;
    for (let k = n >= 0 ? n : MathMax(length + n, 0); k < length; k++) {
        const element = O[k];
        if (element === search || (element !== element && search !== search)) return true;
    }
    return false;
}

export function indexOf(O: Dynamic, search: Dynamic, fromIndex: Dynamic): number {
    receiver(O, "indexOf");
    const length = lengthOf(O);
    if (length === 0) return -1;
    let n = toIntegerOrInfinity(fromIndex);
    if (n === Infinity) return -1;
    if (n === -Infinity) n = 0;
    for (let k = n >= 0 ? n : MathMax(length + n, 0); k < length; k++) {
        if (has(O, k) && O[k] === search) return k;
    }
    return -1;
}

export function join(O: Dynamic, separator: Dynamic): string {
    receiver(O, "join");
    const length = lengthOf(O);
    const sep = separator === undefined ? "," : `${separator}`;
    let result = "";
    for (let k = 0; k < length; k++) {
        if (k > 0) result += sep;
        const element = O[k];
        if (element !== undefined && element !== null) result += `${element}`;
    }
    return result;
}

export function lastIndexOf(O: Dynamic, search: Dynamic, ...rest: Dynamic[]): number {
    receiver(O, "lastIndexOf");
    const length = lengthOf(O);
    if (length === 0) return -1;
    const n = rest.length > 0 ? toIntegerOrInfinity(rest[0]) : length - 1;
    if (n === -Infinity) return -1;
    for (let k = n >= 0 ? MathMin(n, length - 1) : length + n; k >= 0; k--) {
        if (has(O, k) && O[k] === search) return k;
    }
    return -1;
}

export function map(O: Dynamic, callback: Dynamic, thisArg: Dynamic): Dynamic {
    receiver(O, "map");
    const length = lengthOf(O);
    requireCallable(callback);
    const A = arraySpeciesCreate(O, length);
    for (let k = 0; k < length; k++) {
        if (has(O, k)) createDataProperty(A, k, callback.call(thisArg, O[k], k, O));
    }
    return A;
}

export function pop(O: Dynamic): Dynamic {
    receiver(O, "pop");
    const length = lengthOf(O);
    if (length === 0) {
        put(O, "length", 0);
        return undefined;
    }
    const index = length - 1;
    const element = O[index];
    remove(O, index);
    put(O, "length", index);
    return element;
}

export function push(O: Dynamic, ...items: Dynamic[]): number {
    receiver(O, "push");
    let length = lengthOf(O);
    if (length + items.length > MAX_SAFE_INTEGER) {
        throw new TypeError("Pushing " + items.length + " elements on an array-like of length " + length + " is disallowed, as the total surpasses 2**53-1");
    }
    for (const item of items) put(O, length++, item);
    put(O, "length", length);
    return length;
}

function reduceFrom(O: Dynamic, method: string, callback: Dynamic, rest: Dynamic[], right: boolean): Dynamic {
    receiver(O, method);
    const length = lengthOf(O);
    requireCallable(callback);
    let k = right ? length - 1 : 0;
    const step = right ? -1 : 1;
    const inRange = (index: number) => (right ? index >= 0 : index < length);
    let accumulator;
    if (rest.length > 0) {
        accumulator = rest[0];
    } else {
        let present = false;
        for (; !present && inRange(k); k += step) {
            present = has(O, k);
            if (present) accumulator = O[k];
        }
        if (!present) throw new TypeError("Reduce of empty array with no initial value");
    }
    for (; inRange(k); k += step) {
        if (has(O, k)) accumulator = callback(accumulator, O[k], k, O);
    }
    return accumulator;
}

export function reduce(O: Dynamic, callback: Dynamic, ...rest: Dynamic[]): Dynamic {
    return reduceFrom(O, "reduce", callback, rest, false);
}

export function reduceRight(O: Dynamic, callback: Dynamic, ...rest: Dynamic[]): Dynamic {
    return reduceFrom(O, "reduceRight", callback, rest, true);
}

export function reverse(O: Dynamic): Dynamic {
    receiver(O, "reverse");
    const length = lengthOf(O);
    const middle = MathTrunc(length / 2);
    for (let lower = 0; lower !== middle; lower++) {
        const upper = length - lower - 1;
        const lowerExists = has(O, lower);
        const lowerValue = lowerExists ? O[lower] : undefined;
        const upperExists = has(O, upper);
        const upperValue = upperExists ? O[upper] : undefined;
        if (lowerExists && upperExists) {
            put(O, lower, upperValue);
            put(O, upper, lowerValue);
        } else if (upperExists) {
            put(O, lower, upperValue);
            remove(O, upper);
        } else if (lowerExists) {
            remove(O, lower);
            put(O, upper, lowerValue);
        }
    }
    return O;
}

export function shift(O: Dynamic): Dynamic {
    receiver(O, "shift");
    const length = lengthOf(O);
    if (length === 0) {
        put(O, "length", 0);
        return undefined;
    }
    const first = O[0];
    for (let k = 1; k < length; k++) {
        if (has(O, k)) put(O, k - 1, O[k]);
        else remove(O, k - 1);
    }
    remove(O, length - 1);
    put(O, "length", length - 1);
    return first;
}

export function slice(O: Dynamic, start: Dynamic, end: Dynamic): Dynamic {
    receiver(O, "slice");
    const length = lengthOf(O);
    let k = relativeIndex(start, length, 0);
    const final = relativeIndex(end, length, length);
    const count = MathMax(final - k, 0);
    const A = arraySpeciesCreate(O, count);
    let n = 0;
    for (; k < final; k++, n++) {
        if (has(O, k)) createDataProperty(A, n, O[k]);
    }
    put(A, "length", n);
    return A;
}

export function some(O: Dynamic, callback: Dynamic, thisArg: Dynamic): boolean {
    receiver(O, "some");
    const length = lengthOf(O);
    requireCallable(callback);
    for (let k = 0; k < length; k++) {
        if (has(O, k) && callback.call(thisArg, O[k], k, O)) return true;
    }
    return false;
}

export function sort(O: Dynamic, comparator: Dynamic): Dynamic {
    if (comparator !== undefined) requireCallable(comparator);
    receiver(O, "sort");
    const length = lengthOf(O);
    const sorted = sortIndexed(O, length, comparator, false);
    let k = 0;
    for (; k < sorted.length; k++) put(O, k, sorted[k]);
    for (; k < length; k++) {
        if (has(O, k)) remove(O, k);
    }
    return O;
}

export function splice(O: Dynamic, ...args: Dynamic[]): Dynamic {
    receiver(O, "splice");
    const length = lengthOf(O);
    const actualStart = relativeIndex(args[0], length, 0);
    const items = args.slice(2);
    let actualDeleteCount;
    if (args.length === 0) actualDeleteCount = 0;
    else if (args.length === 1) actualDeleteCount = length - actualStart;
    else actualDeleteCount = MathMin(MathMax(toIntegerOrInfinity(args[1]), 0), length - actualStart);
    const itemCount = items.length;
    if (length + itemCount - actualDeleteCount > MAX_SAFE_INTEGER) throw new TypeError("Array too large");
    const A = arraySpeciesCreate(O, actualDeleteCount);
    for (let k = 0; k < actualDeleteCount; k++) {
        const from = actualStart + k;
        if (has(O, from)) createDataProperty(A, k, O[from]);
    }
    put(A, "length", actualDeleteCount);
    if (itemCount < actualDeleteCount) {
        for (let k = actualStart; k < length - actualDeleteCount; k++) {
            const from = k + actualDeleteCount;
            const to = k + itemCount;
            if (has(O, from)) put(O, to, O[from]);
            else remove(O, to);
        }
        for (let k = length; k > length - actualDeleteCount + itemCount; k--) remove(O, k - 1);
    } else if (itemCount > actualDeleteCount) {
        for (let k = length - actualDeleteCount; k > actualStart; k--) {
            const from = k + actualDeleteCount - 1;
            const to = k + itemCount - 1;
            if (has(O, from)) put(O, to, O[from]);
            else remove(O, to);
        }
    }
    for (let k = 0; k < itemCount; k++) put(O, actualStart + k, items[k]);
    put(O, "length", length - actualDeleteCount + itemCount);
    return A;
}

export function toReversed(O: Dynamic): Dynamic {
    receiver(O, "toReversed");
    const length = lengthOf(O);
    const A = arrayCreate(length);
    for (let k = 0; k < length; k++) createDataProperty(A, k, O[length - k - 1]);
    return A;
}

export function toSorted(O: Dynamic, comparator: Dynamic): Dynamic {
    if (comparator !== undefined) requireCallable(comparator);
    receiver(O, "toSorted");
    const length = lengthOf(O);
    const A = arrayCreate(length);
    const sorted = sortIndexed(O, length, comparator, true);
    for (let k = 0; k < length; k++) createDataProperty(A, k, sorted[k]);
    return A;
}

export function toSpliced(O: Dynamic, ...args: Dynamic[]): Dynamic {
    receiver(O, "toSpliced");
    const length = lengthOf(O);
    const actualStart = relativeIndex(args[0], length, 0);
    const items = args.slice(2);
    let actualSkipCount;
    if (args.length === 0) actualSkipCount = 0;
    else if (args.length === 1) actualSkipCount = length - actualStart;
    else actualSkipCount = MathMin(MathMax(toIntegerOrInfinity(args[1]), 0), length - actualStart);
    const newLength = length + items.length - actualSkipCount;
    if (newLength > MAX_SAFE_INTEGER) throw new TypeError("Array too large");
    const A = arrayCreate(newLength);
    let i = 0;
    let r = actualStart + actualSkipCount;
    for (; i < actualStart; i++) createDataProperty(A, i, O[i]);
    for (const item of items) createDataProperty(A, i++, item);
    for (; i < newLength; i++, r++) createDataProperty(A, i, O[r]);
    return A;
}

export function unshift(O: Dynamic, ...items: Dynamic[]): number {
    receiver(O, "unshift");
    const length = lengthOf(O);
    const count = items.length;
    if (count > 0) {
        if (length + count > MAX_SAFE_INTEGER) throw new TypeError("Array too large");
        for (let k = length; k > 0; k--) {
            const from = k - 1;
            const to = k + count - 1;
            if (has(O, from)) put(O, to, O[from]);
            else remove(O, to);
        }
        for (let j = 0; j < count; j++) put(O, j, items[j]);
    }
    put(O, "length", length + count);
    return length + count;
}

export function toString(O: Dynamic): string {
    receiver(O, "toString");
    const joinMethod = O.join;
    if (typeof joinMethod === "function") return joinMethod.call(O);
    return Object.prototype.toString.call(O);
}

// `with` is a reserved word: exported under its property name by the native.
export function withAt(O: Dynamic, index: Dynamic, value: Dynamic): Dynamic {
    receiver(O, "with");
    const length = lengthOf(O);
    const relative = toIntegerOrInfinity(index);
    const actual = relative >= 0 ? relative : length + relative;
    if (actual >= length || actual < 0) throw new RangeError("Array index out of range");
    const A = arrayCreate(length);
    for (let k = 0; k < length; k++) createDataProperty(A, k, k === actual ? value : O[k]);
    return A;
}

// ---------------------------------------------------------------------------------------
// Array.fromAsync.
// ---------------------------------------------------------------------------------------

/** `Array.fromAsync(asyncItems, mapfn?, thisArg?)` with `C` the receiver (§23.1.2.2). */
export async function fromAsync(C: Dynamic, asyncItems: Dynamic, mapfn: Dynamic, thisArg: Dynamic): Promise<Dynamic> {
    if (mapfn !== undefined) requireCallable(mapfn);
    const usingAsyncIterator = asyncItems === null || asyncItems === undefined ? undefined : asyncItems[SymbolAsyncIterator];
    let usingSyncIterator = undefined;
    if (usingAsyncIterator === undefined || usingAsyncIterator === null) {
        usingSyncIterator = asyncItems === null || asyncItems === undefined ? undefined : asyncItems[SymbolIterator];
    }
    const construct = (length?: number) => {
        if (isConstructor(C) && C !== IntrinsicArray) return length === undefined ? new C() : new C(length);
        return length === undefined ? [] : arrayCreate(length);
    };
    if ((usingAsyncIterator !== undefined && usingAsyncIterator !== null) || (usingSyncIterator !== undefined && usingSyncIterator !== null)) {
        const A = construct();
        let iterator;
        let next;
        if (usingAsyncIterator !== undefined && usingAsyncIterator !== null) {
            iterator = requireCallable(usingAsyncIterator).call(asyncItems);
            if (!isObject(iterator)) throw new TypeError("Result of the Symbol.asyncIterator method is not an object");
            next = iterator.next;
        } else {
            const syncIterator = requireCallable(usingSyncIterator).call(asyncItems);
            if (!isObject(syncIterator)) throw new TypeError("Result of the Symbol.iterator method is not an object");
            const syncNext = syncIterator.next;
            iterator = {
                next() {
                    const result = syncNext.call(syncIterator);
                    if (!isObject(result)) throw new TypeError("Iterator result is not an object");
                    const done = !!result.done;
                    return Promise.resolve(result.value).then(
                        (value) => ({ value, done }),
                        (error) => {
                            if (!done) {
                                const ret = syncIterator.return;
                                if (ret !== undefined && ret !== null) ret.call(syncIterator);
                            }
                            throw error;
                        },
                    );
                },
                return() {
                    const ret = syncIterator.return;
                    if (ret === undefined || ret === null) return Promise.resolve({ value: undefined, done: true });
                    return Promise.resolve(ret.call(syncIterator));
                },
            };
            next = iterator.next;
        }
        const close = async () => {
            const ret = iterator.return;
            if (ret !== undefined && ret !== null) await ret.call(iterator);
        };
        for (let k = 0; ; k++) {
            if (k >= MAX_SAFE_INTEGER) {
                const error = new TypeError("Array too large");
                await close();
                throw error;
            }
            const result = await next.call(iterator);
            if (!isObject(result)) throw new TypeError("Iterator result is not an object");
            if (result.done) {
                put(A, "length", k);
                return A;
            }
            let value = result.value;
            try {
                if (mapfn !== undefined) value = await mapfn.call(thisArg, value, k);
                createDataProperty(A, k, value);
            } catch (error) {
                try {
                    await close();
                } catch {}
                throw error;
            }
        }
    }
    const arrayLike = asyncItems;
    if (arrayLike === null || arrayLike === undefined) throw new TypeError(`${describe(arrayLike)} is not iterable`);
    const length = lengthOf(arrayLike);
    const A = construct(length);
    for (let k = 0; k < length; k++) {
        let value = await arrayLike[k];
        if (mapfn !== undefined) value = await mapfn.call(thisArg, value, k);
        createDataProperty(A, k, value);
    }
    put(A, "length", length);
    return A;
}

// ---------------------------------------------------------------------------------------
// Object.
// ---------------------------------------------------------------------------------------

function groupKeyed(items: Dynamic, callback: Dynamic, propertyKeys: boolean): Array<[Dynamic, Dynamic[]]> {
    if (items === null || items === undefined) throw new TypeError(`${describe(items)} is not iterable`);
    requireCallable(callback);
    const groups: Array<[Dynamic, Dynamic[]]> = [];
    const find = (key: Dynamic) => {
        for (const group of groups) {
            const existing = group[0];
            if (existing === key || (existing !== existing && key !== key)) return group;
        }
        return undefined;
    };
    let k = 0;
    for (const value of items) {
        let key = callback(value, k);
        if (propertyKeys) {
            key = typeof key === "symbol" ? key : `${key}`;
        } else if (key === 0) {
            key = 0;
        }
        const group = find(key);
        if (group === undefined) groups.push([key, [value]]);
        else group[1].push(value);
        k++;
    }
    return groups;
}

/** `Object.groupBy(items, callback)`: a null-prototype object of arrays. */
export function groupBy(items: Dynamic, callback: Dynamic): Dynamic {
    const groups = groupKeyed(items, callback, true);
    const result = ObjectCreate(null);
    for (const [key, values] of groups) createDataProperty(result, key, values);
    return result;
}

// ---------------------------------------------------------------------------------------
// Error.prepareStackTrace and CallSite (V8's stack trace API as Bun implements it).
// ---------------------------------------------------------------------------------------

/** A captured frame as the native passes it: `[functionName, fileName, line, column, toplevel, async]`. */
type Frame = [string, string, number, number, boolean, boolean];

const callSiteFrames = new WeakMap<object, Frame>();

function frameOf(site: Dynamic): Frame {
    const frame = callSiteFrames.get(site);
    if (frame === undefined) throw new TypeError("CallSite operation called on non-CallSite object");
    return frame;
}

/** The text of one frame in a default stack trace: `name (file:line:col)` or `file:line:col`. */
function formatFrame(frame: Frame): string {
    const location = `${frame[1]}:${frame[2]}:${frame[3]}`;
    const text = frame[0].length > 0 ? `${frame[0]} (${location})` : location;
    return frame[5] ? `async ${text}` : text;
}

/** A stack frame handed to `Error.prepareStackTrace`. */
class CallSite {
    getThis(): undefined {
        frameOf(this);
        return undefined;
    }
    getTypeName(): string {
        frameOf(this);
        return "undefined";
    }
    getFunction(): undefined {
        frameOf(this);
        return undefined;
    }
    getFunctionName(): string {
        return frameOf(this)[0];
    }
    getMethodName(): string {
        return frameOf(this)[0];
    }
    getFileName(): string {
        return frameOf(this)[1];
    }
    getLineNumber(): number {
        return frameOf(this)[2];
    }
    getColumnNumber(): number {
        return frameOf(this)[3];
    }
    getScriptId(): string {
        frameOf(this);
        return "0";
    }
    getEvalOrigin(): undefined {
        return undefined;
    }
    getScriptNameOrSourceURL(): string {
        return frameOf(this)[1];
    }
    isToplevel(): boolean {
        return frameOf(this)[4];
    }
    isEval(): boolean {
        frameOf(this);
        return false;
    }
    isNative(): boolean {
        frameOf(this);
        return false;
    }
    isConstructor(): boolean {
        frameOf(this);
        return false;
    }
    isAsync(): boolean {
        return frameOf(this)[5];
    }
    isPromiseAll(): boolean {
        frameOf(this);
        return false;
    }
    getPromiseIndex(): null {
        frameOf(this);
        return null;
    }
    toString(): string {
        return formatFrame(frameOf(this));
    }
    toJSON(): Dynamic {
        const frame = frameOf(this);
        return { sourceURL: frame[1], lineNumber: frame[2], columnNumber: frame[3], functionName: frame[0] };
    }
}

/** `Error.prepareStackTrace`'s default (Bun's `ErrorPrepareStackTrace`): the stack text. */
export function defaultPrepareStackTrace(error: Dynamic, callSites: Dynamic): string {
    if (!(error instanceof Error)) throw new TypeError("First argument must be an Error object");
    const header = errorHeader(error);
    let text = header;
    if (ArrayIsArray(callSites)) {
        for (const site of callSites) text += `\n    at ${site}`;
    }
    return text;
}

function errorHeader(error: Dynamic): string {
    const name = error.name === undefined ? "Error" : `${error.name}`;
    const message = error.message === undefined ? "" : `${error.message}`;
    if (name.length === 0) return message;
    if (message.length === 0) return name;
    return `${name}: ${message}`;
}

/** The `stack` of `error` with a user `Error.prepareStackTrace` (`prepare`): its result for
 * the error and a fresh `CallSite` per frame. */
export function prepareStackTrace(error: Dynamic, prepare: Dynamic, frames: Frame[]): Dynamic {
    const callSites = [];
    for (const frame of frames) {
        const site = new CallSite();
        callSiteFrames.set(site, frame);
        callSites.push(site);
    }
    return prepare(error, callSites);
}
