// internal:bun/equals — shared by Bun.deepEquals and bun:test (bindings.cpp
// `Bun__deepEquals<isStrict, enableAsymmetricMatchers>` with `specialObjectsDequal`, and
// `Bun__deepMatch` behind `toMatchObject`/`expect.objectContaining`).
//
// x2 has no JSC cell types, so each JSC type test is a brand check (`node:util/types`) and
// the structure fast path of `Bun__deepEquals` is taken for objects without own accessors or
// index keys (what `canPerformFastPropertyEnumeration` accepts for a plain JSC object).
// Asymmetric matchers (asymmetric.ts) answer through the `asymmetricMatch` symbol, the
// counterpart of JSC's `JSDOMWrapper` type test plus `matchAsymmetricMatcher`.
// Python values with no JS object model (tuples, bytes, ndarrays, …: `isForeignPython`) have
// no properties to compare: they are equal when Python's `bool(a == b)` says so, and under
// `toStrictEqual` only of the same type.

import * as builtins from "py:builtins";
import * as operator from "py:_operator";
import { deepEqualsWithStack } from "internal:runtime";
import { isProxy } from "internal:types";
import { isForeignPython } from "internal:util/inspect";
import * as types from "node:util/types";
import { ArrayPrototypeFilter, ObjectGetOwnPropertyDescriptor, ObjectGetPrototypeOf } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/**
 * The method an asymmetric matcher (`expect.any(...)`, `expect.objectContaining(...)`, a
 * custom matcher from `expect.extend`) answers `matchAsymmetricMatcher` with: called with the
 * other value, returns whether it matches, its `.not` already applied.
 */
export const asymmetricMatch: unique symbol = Symbol("bun:test asymmetricMatch");

/** Whether `value` is one of `bun:test`'s asymmetric matcher objects. */
export function isAsymmetricMatcher(value: unknown): boolean {
    return (
        value !== null &&
        typeof value === "object" &&
        typeof (value as Dynamic)[asymmetricMatch] === "function"
    );
}

/** JSC's empty `JSValue`: a property or element that does not exist. */
const EMPTY: unique symbol = Symbol("empty");
type Slot = unknown | typeof EMPTY;

/** The `(v1, v2)` pairs being compared, for cycles (`stack` in `Bun__deepEquals`). */
interface Stack {
    pairs: [unknown, unknown][];
    matchers: boolean;
}

function isObjectLike(value: unknown): value is Dynamic {
    return value !== null && (typeof value === "object" || typeof value === "function");
}

/** Own enumerable keys, strings then symbols (`getOwnPropertyNames(StringsAndSymbols)`). */
function ownEnumerableKeys(object: Dynamic): PropertyKey[] {
    const keys: PropertyKey[] = Object.keys(object);
    for (const symbol of Object.getOwnPropertySymbols(object)) {
        if (Object.prototype.propertyIsEnumerable.call(object, symbol)) keys.push(symbol);
    }
    return keys;
}

/** `JSObject::getPropertyNames(StringsAndSymbols, DontEnum excluded)`: enumerable keys of the
 * object and its prototype chain (`for…in` order), then the enumerable symbols of the chain. */
export function enumerableKeys(object: Dynamic): PropertyKey[] {
    const keys: PropertyKey[] = [];
    for (const key in object) keys.push(key);
    const seen = new Set<symbol>();
    for (let current = object; current !== null && current !== undefined; current = Object.getPrototypeOf(current)) {
        for (const symbol of Object.getOwnPropertySymbols(current)) {
            if (seen.has(symbol)) continue;
            seen.add(symbol);
            if (Object.prototype.propertyIsEnumerable.call(current, symbol)) keys.push(symbol);
        }
    }
    return keys;
}

/** `getIfPropertyExists`: the value of `key` anywhere on the chain, or `EMPTY`. */
function getIfExists(object: Dynamic, key: PropertyKey): Slot {
    return key in object ? object[key] : EMPTY;
}

/** `getIndexWithoutAccessors`: an own data element, or `EMPTY` for a hole, an accessor or an
 * index past the end. */
function indexWithoutAccessors(object: Dynamic, index: number): Slot {
    const descriptor = Object.getOwnPropertyDescriptor(object, index);
    if (descriptor === undefined || !("value" in descriptor)) return EMPTY;
    return descriptor.value;
}

/** Whether `object` has an own accessor or index key: JSC then leaves the structure fast path
 * (`canPerformFastPropertyEnumeration`). */
function needsSlowEnumeration(object: Dynamic): boolean {
    if (isProxy(object)) return true;
    for (const key of Reflect.ownKeys(object)) {
        if (typeof key === "string" && key !== "" && String(Number(key) >>> 0) === key && Number(key) !== 4294967295) {
            return true;
        }
        const descriptor = Object.getOwnPropertyDescriptor(object, key);
        if (descriptor !== undefined && !("value" in descriptor)) return true;
    }
    return false;
}

/** `JSObject::calculatedClassName`: the name of the constructor on the prototype, else
 * "Object". A constructor whose `name` is not a string (a class with a `static name` of
 * another type) stands for itself, so distinct such constructors never compare equal. */
function className(object: Dynamic): unknown {
    const proto = Object.getPrototypeOf(object);
    if (proto === null || proto === undefined) return "Object";
    const ctor = proto.constructor;
    if (typeof ctor !== "function") return "Object";
    const name = ctor.name;
    if (typeof name !== "string") return ctor;
    return name !== "" ? name : "Object";
}

const ERROR_TYPES: Dynamic[] = ArrayPrototypeFilter([
    EvalError,
    RangeError,
    ReferenceError,
    SyntaxError,
    TypeError,
    URIError,
    (globalThis as Dynamic).AggregateError,
    Error,
], (ctor) => typeof ctor === "function");

/** `ErrorInstance::errorType`: the built-in error class an error was created as. */
function errorType(error: Dynamic): unknown {
    for (const ctor of ERROR_TYPES) if (error instanceof ctor) return ctor;
    return undefined;
}

/** `sanitizedNameString`/`sanitizedMessageString`: the property as text, "" when absent. */
function sanitized(error: Dynamic, key: "name" | "message"): string {
    const value = error[key];
    if (value === undefined) return key === "name" ? "Error" : "";
    return String(value);
}

/** The JSC runtime type of an error's `cause`, compared by strict equality. */
function runtimeTypeForCause(value: unknown): string {
    if (value === null) return "null";
    if (typeof value === "number") return Number.isInteger(value) && !Object.is(value, -0) ? "int" : "double";
    return typeof value;
}

/** Whether a typed array or boxed string has properties beyond its synthesized elements
 * (`hasExtraOwnProperties`). */
function hasExtraOwnProperties(object: Dynamic, length: number): boolean {
    for (const key of Reflect.ownKeys(object)) {
        if (typeof key !== "string") return true;
        const index = Number(key);
        if (!(String(index >>> 0) === key && index < length)) return true;
    }
    return false;
}

/** The kind of a `JSDOMWrapper` the comparison knows (Bun's URL/URLSearchParams/Headers). */
function domKind(value: unknown): "url" | "params" | "headers" | undefined {
    const g: Dynamic = globalThis;
    if (typeof g.URL === "function" && value instanceof g.URL) return "url";
    if (typeof g.URLSearchParams === "function" && value instanceof g.URLSearchParams) return "params";
    if (typeof g.Headers === "function" && value instanceof g.Headers) return "headers";
    return undefined;
}

/** Whether two URLSearchParams/Headers hold the same entries (`wrapped.get(key) == value`). */
function sameEntries(left: Dynamic, right: Dynamic): boolean {
    if ([...left].length !== [...right].length) return false;
    for (const [key, value] of left) {
        const other = right.get(key);
        if (other === null || other !== value) return false;
    }
    return true;
}

// Strict views with extra properties reach this path. Shadowing a metadata property
// does not change the byte range or run its getter when Bun compares the contents.
const typedArrayPrototype = ObjectGetPrototypeOf(Uint8Array.prototype);
function viewGetter(key: string) {
    return ObjectGetOwnPropertyDescriptor(typedArrayPrototype, key)!.get!;
}
const viewLength = viewGetter("length");
const viewByteLength = viewGetter("byteLength");
const viewByteOffset = viewGetter("byteOffset");
const viewBuffer = viewGetter("buffer");

/** The byte contents of an ArrayBuffer view or buffer. */
function bytes(value: Dynamic): Uint8Array {
    return ArrayBuffer.isView(value)
        ? new Uint8Array(viewBuffer.call(value), viewByteOffset.call(value), viewByteLength.call(value))
        : new Uint8Array(value);
}

function equalBytes(left: Uint8Array, right: Uint8Array): boolean {
    if (left.length !== right.length) return false;
    for (let i = 0; i < left.length; i++) if (left[i] !== right[i]) return false;
    return true;
}

/** `specialObjectsDequal(c1, c2)`: `true`/`false` when the kind of `c1` decides, `undefined`
 * to continue with the generic comparison. */
function specialObjectsDequal(strict: boolean, stack: Stack, c1: Dynamic, c2: Dynamic): boolean | undefined {
    if (types.isSet(c1)) {
        if (!types.isSet(c2)) return false;
        if (c1.size !== c2.size) return false;
        for (const key1 of c1) {
            if (c2.has(key1)) continue;
            let found = false;
            for (const key2 of c2) {
                if (deepEqualsAt(strict, key1, key2, stack, false)) {
                    found = true;
                    break;
                }
            }
            if (!found) return false;
        }
        return true;
    }
    if (types.isMap(c1)) {
        if (!types.isMap(c2)) return false;
        if (c1.size !== c2.size) return false;
        for (const [key1, value1] of c1) {
            let value2 = c2.get(key1);
            if (value2 === undefined) {
                let found = false;
                for (const [key2, candidate] of c2) {
                    value2 = candidate;
                    if (deepEqualsAt(strict, key1, key2, stack, false)) {
                        found = true;
                        break;
                    }
                }
                if (!found) return false;
            }
            if (!deepEqualsAt(strict, value1, value2, stack, false)) return false;
        }
        return true;
    }
    if (types.isAnyArrayBuffer(c1)) {
        if (!types.isAnyArrayBuffer(c2)) return false;
        if (c1.byteLength !== c2.byteLength) return false;
        if (types.isSharedArrayBuffer(c1) !== types.isSharedArrayBuffer(c2)) return false;
        if (c1.detached === true || c2.detached === true) return false;
        return equalBytes(bytes(c1), bytes(c2));
    }
    if (types.isDate(c1)) {
        if (!types.isDate(c2)) return false;
        return c1.getTime() === c2.getTime();
    }
    if (types.isRegExp(c1)) {
        if (!types.isRegExp(c2)) return false;
        return c1.source === c2.source && c1.flags === c2.flags;
    }
    if (types.isNativeError(c1) && !types.isNativeError(c2)) return false;
    if (types.isNativeError(c1)) return errorsEqual(strict, stack, c1, c2);
    if (types.isTypedArray(c1)) {
        const kind = typedArrayKind(c1);
        if (!types.isTypedArray(c2) || kind !== typedArrayKind(c2)) return false;
        const length = viewLength.call(c1);
        const compareOwnProperties =
            strict && (hasExtraOwnProperties(c1, length) || hasExtraOwnProperties(c2, viewLength.call(c2)));
        if (viewByteLength.call(c1) !== viewByteLength.call(c2)) return false;
        let contentsEqual: boolean;
        if (!strict && (kind === "Float16Array" || kind === "Float32Array" || kind === "Float64Array")) {
            contentsEqual = true;
            for (let i = 0; i < length; i++) {
                if (c1[i] !== c2[i]) {
                    contentsEqual = false;
                    break;
                }
            }
        } else {
            contentsEqual = equalBytes(bytes(c1), bytes(c2));
        }
        if (!contentsEqual) return false;
        if (compareOwnProperties) return undefined;
        return true;
    }
    if (types.isStringObject(c1)) {
        if (!types.isStringObject(c2)) return false;
        if (className(c1) !== className(c2)) return false;
        if (String.prototype.valueOf.call(c1) !== String.prototype.valueOf.call(c2)) return false;
        if (strict) {
            const extra =
                hasExtraOwnProperties(c1, String.prototype.valueOf.call(c1).length) ||
                hasExtraOwnProperties(c2, String.prototype.valueOf.call(c2).length);
            if (extra) return undefined;
        }
        return true;
    }
    if (typeof c1 === "function") return false;
    const dom1 = domKind(c1);
    const dom2 = domKind(c2);
    if (dom1 !== undefined && dom2 !== undefined) {
        if (dom1 === "url" && dom2 === "url") {
            if (c1.href !== c2.href) return false;
        } else if (dom1 === dom2) {
            if (!sameEntries(c1, c2)) return false;
        } else if (strict) {
            return false;
        }
        return undefined;
    }
    if (c1 === globalThis || c2 === globalThis) return false;
    if (types.isNumberObject(c1) || types.isBooleanObject(c1)) {
        const kind = types.isNumberObject(c1) ? "number" : "boolean";
        if (!(kind === "number" ? types.isNumberObject(c2) : types.isBooleanObject(c2))) return false;
        if (!Object.is(c1.valueOf(), c2.valueOf())) return false;
        return undefined;
    }
    if (types.isSymbolObject(c1) || types.isBigIntObject(c1)) {
        if (types.isSymbolObject(c1) !== types.isSymbolObject(c2) || types.isBigIntObject(c1) !== types.isBigIntObject(c2)) {
            return false;
        }
        if (!Object.is(c1.valueOf(), c2.valueOf())) return false;
    }
    return undefined;
}

/** The brand checks of the typed array classes (the JSC cell types). */
const TYPED_ARRAY_KINDS: [string, (value: unknown) => boolean][] = [
    ["Int8Array", types.isInt8Array],
    ["Uint8Array", types.isUint8Array],
    ["Uint8ClampedArray", types.isUint8ClampedArray],
    ["Int16Array", types.isInt16Array],
    ["Uint16Array", types.isUint16Array],
    ["Int32Array", types.isInt32Array],
    ["Uint32Array", types.isUint32Array],
    ["Float16Array", types.isFloat16Array],
    ["Float32Array", types.isFloat32Array],
    ["Float64Array", types.isFloat64Array],
    ["BigInt64Array", types.isBigInt64Array],
    ["BigUint64Array", types.isBigUint64Array],
];

/** The concrete typed array class of `value`; Uint8ClampedArray is tested before Uint8Array
 * in case a runtime derives one from the other. */
function typedArrayKind(value: unknown): string {
    if (types.isUint8ClampedArray(value)) return "Uint8ClampedArray";
    for (const [name, test] of TYPED_ARRAY_KINDS) if (test(value)) return name;
    return "";
}

/** The `ErrorInstanceType` arm of `specialObjectsDequalSlow`. */
function errorsEqual(strict: boolean, stack: Stack, left: Dynamic, right: Dynamic): boolean {
    if (errorType(left) !== errorType(right)) return false;
    if (sanitized(left, "name") !== sanitized(right, "name")) return false;
    if (sanitized(left, "message") !== sanitized(right, "message")) return false;
    if (strict && runtimeTypeForCause(left.cause) !== runtimeTypeForCause(right.cause)) return false;
    if (strict && "cause" in left !== "cause" in right) return false;
    if (!deepEqualsAt(strict, left.cause, right.cause, stack, true)) return false;
    // `.stack` is not compared.
    const skipped = (key: PropertyKey) => key === "stack";
    const a1 = enumerableKeys(left);
    const a2 = enumerableKeys(right);
    if (strict && a1.length !== a2.length) return false;
    let i = 0;
    for (; i < a1.length; i++) {
        if (skipped(a1[i])) continue;
        const prop1 = left[a1[i]];
        const prop2 = getIfExists(right, a1[i]);
        if (!strict && prop1 === undefined && prop2 === EMPTY) continue;
        if (prop2 === EMPTY) return false;
        if (!deepEqualsAt(strict, prop1, prop2, stack, true)) return false;
    }
    for (; i < a2.length; i++) {
        if (skipped(a2[i])) continue;
        if (getIfExists(right, a2[i]) !== undefined) return false;
    }
    return true;
}

/** `Bun__deepEquals<isStrict, enableAsymmetricMatchers = true>`. */
function deepEqualsAt(strict: boolean, v1: Slot, v2: Slot, stack: Stack, addToStack: boolean): boolean {
    // Asymmetric matchers can match any kind of value, so they come before primitives.
    if (stack.matchers) {
        if (isAsymmetricMatcher(v2)) return (v2 as Dynamic)[asymmetricMatch](v1 === EMPTY ? undefined : v1);
        if (isAsymmetricMatcher(v1)) return (v1 as Dynamic)[asymmetricMatch](v2 === EMPTY ? undefined : v2);
    }

    if (v1 !== EMPTY && v2 !== EMPTY && Object.is(v1, v2)) return true;
    if (v1 === EMPTY || v2 === EMPTY) return (v1 === EMPTY) === (v2 === EMPTY);
    if (!isObjectLike(v1) || !isObjectLike(v2)) return false;

    const { pairs } = stack;
    const length = pairs.length;
    if (!stack.matchers && length !== 0) {
        const equal = deepEqualsWithStack(v1, v2, strict, pairs);
        if (equal !== undefined) return equal;
    }
    for (let i = 0; i < length; i++) {
        const [first, second] = pairs[i];
        if (first === v1) return second === v2;
        if (second === v2) return false;
    }
    if (addToStack) pairs.push([v1, v2]);
    try {
        return compareObjects(strict, stack, v1, v2);
    } finally {
        if (addToStack) pairs.length = length;
    }
}

function compareObjects(strict: boolean, stack: Stack, o1: Dynamic, o2: Dynamic): boolean {
    if (isForeignPython(o1) || isForeignPython(o2)) return pythonEquals(strict, o1, o2);
    let special = specialObjectsDequal(strict, stack, o1, o2);
    if (special !== undefined) return special;
    special = specialObjectsDequal(strict, stack, o2, o1);
    if (special !== undefined) return special;

    const v1Array = Array.isArray(o1);
    const v2Array = Array.isArray(o2);
    if (v1Array !== v2Array) return false;

    if (v1Array && v2Array && !(isProxy(o1) || isProxy(o2))) {
        const array1Length: number = o1.length;
        const array2Length: number = o2.length;
        if (strict && array1Length !== array2Length) return false;
        let i = 0;
        for (; i < array1Length; i++) {
            let left = indexWithoutAccessors(o1, i);
            let right = indexWithoutAccessors(o2, i);
            if (strict) {
                if (left === EMPTY && right === EMPTY) continue;
                if (left === EMPTY || right === EMPTY) return false;
            } else if ((left === EMPTY || right === EMPTY) && (left === undefined || right === undefined)) {
                continue;
            }
            // A matcher gets what reading the element gives: the value of a getter, undefined
            // for a hole or past the end.
            if (stack.matchers) {
                if (left === EMPTY && isAsymmetricMatcher(right)) left = o1[i];
                else if (right === EMPTY && isAsymmetricMatcher(left)) right = o2[i];
            }
            if (!deepEqualsAt(strict, left, right, stack, true)) return false;
        }
        for (; i < array2Length; i++) {
            const right = indexWithoutAccessors(o2, i);
            if (right === EMPTY || right === undefined) continue;
            return false;
        }
        // Only the own enumerable symbols of arrays are compared (`PropertyNameMode::Symbols`).
        const a1 = ownEnumerableKeys(o1).filter((key) => typeof key === "symbol");
        const a2 = ownEnumerableKeys(o2).filter((key) => typeof key === "symbol");
        if (strict && a1.length !== a2.length) return false;
        for (const key of a1) {
            const prop1 = o1[key];
            const prop2 = getIfExists(o2, key);
            if (!strict && prop1 === undefined && prop2 === EMPTY) continue;
            if (prop2 === EMPTY) return false;
            if (!deepEqualsAt(strict, prop1, prop2, stack, true)) return false;
        }
        return true;
    }

    if (strict && className(o1) !== className(o2)) return false;

    if (!needsSlowEnumeration(o1) && !needsSlowEnumeration(o2)) {
        // The structure fast path: own properties only.
        const pairs: unknown[] = [];
        const keys1 = ownEnumerableKeys(o1);
        for (const key of keys1) {
            const left = o1[key];
            let right: Slot = EMPTY;
            const descriptor = Object.getOwnPropertyDescriptor(o2, key);
            if (descriptor !== undefined && (!strict || descriptor.enumerable)) right = descriptor.value;
            if (!strict && left === undefined && right === EMPTY) continue;
            if (right === EMPTY) return false;
            pairs.push(left, right);
        }
        let remain = keys1.length;
        for (const key of ownEnumerableKeys(o2)) {
            if (!strict && o2[key] === undefined) continue;
            if (!Object.prototype.hasOwnProperty.call(o1, key)) return false;
            if (remain === 0) return false;
            remain--;
        }
        for (let i = 0; i < pairs.length; i += 2) {
            const left = pairs[i];
            const right = pairs[i + 1];
            if (Object.is(left, right)) continue;
            if (!deepEqualsAt(strict, left, right, stack, true)) return false;
        }
        return true;
    }

    const a1 = enumerableKeys(o1);
    const a2 = enumerableKeys(o2);
    if (strict && a1.length !== a2.length) return false;
    let i = 0;
    for (; i < a1.length; i++) {
        const prop1 = o1[a1[i]];
        const prop2 = getIfExists(o2, a1[i]);
        if (!strict && prop1 === undefined && prop2 === EMPTY) continue;
        if (prop2 === EMPTY) return false;
        if (!deepEqualsAt(strict, prop1, prop2, stack, true)) return false;
    }
    for (; i < a2.length; i++) {
        if (getIfExists(o2, a2[i]) !== undefined) return false;
    }
    return true;
}

/**
 * Python `bool(a == b)`, the type first when `strict`. Throws what `==` or `bool` raises
 * (`ValueError` for numpy arrays of more than one element).
 */
function pythonEquals(strict: boolean, a: unknown, b: unknown): boolean {
    if (strict && builtins.type(a) !== builtins.type(b)) return false;
    return builtins.bool(operator.eq(a, b));
}

/**
 * Bun's `jestDeepEquals` (`strict` false: `toEqual`) and `jestStrictDeepEquals` (`strict`
 * true: `toStrictEqual`), asymmetric matchers included.
 */
export function equals(a: unknown, b: unknown, strict: boolean): boolean {
    return deepEqualsAt(strict, a, b, { pairs: [], matchers: true }, true);
}

/** Semantic path of native `Bun.deepEquals` for comparisons that need the JS object model. */
export function deepEqualsSlow(a: unknown, b: unknown, strict: boolean): boolean {
    return deepEqualsAt(strict, a, b, { pairs: [], matchers: false }, true);
}

/**
 * `Bun__deepMatch<true>`: whether `object` has every enumerable property of `subset` with an
 * equal value (`toMatchObject`, `expect.objectContaining`, snapshot property matchers).
 * Nested objects match as subsets again, or exactly (loose `equals`) inside
 * `objectContaining` (`isMatchingObjectContaining`). With `replacePropsWithAsymmetricMatchers`,
 * a property an asymmetric matcher accepted is replaced by the matcher on the other side, so a
 * diff of the two objects only shows real mismatches.
 */
export function deepMatch(
    object: unknown,
    subset: unknown,
    replacePropsWithAsymmetricMatchers: boolean,
    isMatchingObjectContaining: boolean,
): boolean {
    return deepMatchAt(object, new Set(), subset, new Set(), replacePropsWithAsymmetricMatchers, isMatchingObjectContaining);
}

/** `putDirectMayBeIndex`: an own data property, whatever setters the chain has. */
function putDirect(object: Dynamic, key: PropertyKey, value: unknown): void {
    Object.defineProperty(object, key, { value, writable: true, enumerable: true, configurable: true });
}

function deepMatchAt(
    objValue: Dynamic,
    seenObj: Set<unknown>,
    subsetValue: Dynamic,
    seenSubset: Set<unknown>,
    replace: boolean,
    isMatchingObjectContaining: boolean,
): boolean {
    if (objValue === subsetValue) return true;
    if (isForeignPython(objValue) || isForeignPython(subsetValue)) return pythonEquals(false, objValue, subsetValue);
    const subsetProps = enumerableKeys(subsetValue);
    const objIsArray = Array.isArray(objValue);
    if (objIsArray && Array.isArray(subsetValue)) {
        if (objValue.length !== subsetValue.length) return false;
        if (enumerableKeys(objValue).length !== subsetProps.length) return false;
    }
    for (const property of subsetProps) {
        const prop = getIfExists(objValue, property);
        if (prop === EMPTY) return false;
        const subsetProp = subsetValue[property];
        if (isAsymmetricMatcher(subsetProp)) {
            if (!(subsetProp as Dynamic)[asymmetricMatch](prop)) return false;
            if (replace) putDirect(objValue, property, subsetProp);
            continue;
        }
        if (isAsymmetricMatcher(prop)) {
            if (!(prop as Dynamic)[asymmetricMatch](subsetProp)) return false;
            if (replace) putDirect(subsetValue, property, prop);
            continue;
        }
        if (isObjectLike(subsetProp) && isObjectLike(prop)) {
            if (isMatchingObjectContaining) {
                if (!equals(prop, subsetProp, false)) return false;
            } else {
                const newProp = !seenObj.has(prop);
                const newSubset = !seenSubset.has(subsetProp);
                seenObj.add(prop);
                seenSubset.add(subsetProp);
                if (!newProp || !newSubset) continue;
                if (!deepMatchAt(prop, seenObj, subsetProp, seenSubset, replace, isMatchingObjectContaining)) {
                    return false;
                }
            }
        } else if (!Object.is(prop, subsetProp)) {
            return false;
        }
    }
    return true;
}
