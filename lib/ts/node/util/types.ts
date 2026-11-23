// node:util/types — brand checks for built-in object kinds.
//
// Ported from Node.js lib/internal/util/types.js and the predicates of its native
// `types` binding. x2's built-in kinds are runtime types, so each check is an
// `instanceof` against the constructor or a Python type test:
// - functions classify by their code flags (generator / coroutine / async generator);
// - generator objects are the runtime's generator and async-generator types;
// - errors include Python exceptions (`BaseException`), which JS code can catch;
// - module namespace objects are module objects;
// - proxies and weak collections come from the native `internal:types` checks.
// A check for a kind the runtime does not provide (a global that is absent) is
// `false`, since no such value can exist. `isExternal` (V8 embedder values) and
// `isKeyObject`/`isCryptoKey` (no crypto key objects) are always `false` for the
// same reason.

import * as builtins from "py:builtins";
import { isProxy, isWeakMap, isWeakSet } from "internal:types";
import { functionKind } from "internal:util/inspect";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const G: Dynamic = globalThis;

/** `value instanceof globalThis[name]`, `false` while the runtime has no such global. */
function instanceOfGlobal(value: unknown, name: string): boolean {
	const ctor = G[name];
	return typeof ctor === "function" && value instanceof ctor;
}

function isObjectLike(value: unknown): boolean {
	return value !== null && (typeof value === "object" || typeof value === "function");
}

function toStringTag(value: unknown): string {
	return Object.prototype.toString.call(value);
}

function* generatorProbe(): Generator<never> {}
async function* asyncGeneratorProbe(): AsyncGenerator<never> {}
const GeneratorType: Dynamic = builtins.type(generatorProbe());
const AsyncGeneratorType: Dynamic = builtins.type(asyncGeneratorProbe());
const ModuleType: Dynamic = builtins.type(builtins);

export function isArgumentsObject(value: unknown): boolean {
	return isObjectLike(value) && toStringTag(value) === "[object Arguments]";
}

export function isArrayBuffer(value: unknown): boolean {
	return instanceOfGlobal(value, "ArrayBuffer");
}

export function isSharedArrayBuffer(value: unknown): boolean {
	return instanceOfGlobal(value, "SharedArrayBuffer");
}

export function isAnyArrayBuffer(value: unknown): boolean {
	return isArrayBuffer(value) || isSharedArrayBuffer(value);
}

export function isArrayBufferView(value: unknown): boolean {
	return ArrayBuffer.isView(value);
}

export function isDataView(value: unknown): boolean {
	return instanceOfGlobal(value, "DataView");
}

export function isTypedArray(value: unknown): boolean {
	return ArrayBuffer.isView(value) && !isDataView(value);
}

export function isUint8Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Uint8Array");
}

export function isUint8ClampedArray(value: unknown): boolean {
	return instanceOfGlobal(value, "Uint8ClampedArray");
}

export function isUint16Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Uint16Array");
}

export function isUint32Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Uint32Array");
}

export function isInt8Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Int8Array");
}

export function isInt16Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Int16Array");
}

export function isInt32Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Int32Array");
}

export function isFloat16Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Float16Array");
}

export function isFloat32Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Float32Array");
}

export function isFloat64Array(value: unknown): boolean {
	return instanceOfGlobal(value, "Float64Array");
}

export function isBigInt64Array(value: unknown): boolean {
	return instanceOfGlobal(value, "BigInt64Array");
}

export function isBigUint64Array(value: unknown): boolean {
	return instanceOfGlobal(value, "BigUint64Array");
}

export function isAsyncFunction(value: unknown): boolean {
	if (typeof value !== "function") return false;
	const kind = functionKind(value);
	return kind === "AsyncFunction" || kind === "AsyncGeneratorFunction";
}

export function isGeneratorFunction(value: unknown): boolean {
	if (typeof value !== "function") return false;
	const kind = functionKind(value);
	return kind === "GeneratorFunction" || kind === "AsyncGeneratorFunction";
}

export function isGeneratorObject(value: unknown): boolean {
	return builtins.isinstance(value, GeneratorType) || builtins.isinstance(value, AsyncGeneratorType);
}

export function isPromise(value: unknown): boolean {
	return instanceOfGlobal(value, "Promise");
}

export function isRegExp(value: unknown): boolean {
	return instanceOfGlobal(value, "RegExp");
}

export function isDate(value: unknown): boolean {
	return instanceOfGlobal(value, "Date");
}

/** JS errors and Python exceptions. */
export function isNativeError(value: unknown): boolean {
	return value instanceof Error || builtins.isinstance(value, builtins.BaseException);
}

export function isMap(value: unknown): boolean {
	return instanceOfGlobal(value, "Map");
}

export function isSet(value: unknown): boolean {
	return instanceOfGlobal(value, "Set");
}

export function isMapIterator(value: unknown): boolean {
	return isObjectLike(value) && toStringTag(value) === "[object Map Iterator]";
}

export function isSetIterator(value: unknown): boolean {
	return isObjectLike(value) && toStringTag(value) === "[object Set Iterator]";
}

export function isNumberObject(value: unknown): boolean {
	return typeof value === "object" && instanceOfGlobal(value, "Number");
}

export function isStringObject(value: unknown): boolean {
	return typeof value === "object" && instanceOfGlobal(value, "String");
}

export function isBooleanObject(value: unknown): boolean {
	return typeof value === "object" && instanceOfGlobal(value, "Boolean");
}

export function isBigIntObject(value: unknown): boolean {
	return typeof value === "object" && instanceOfGlobal(value, "BigInt");
}

export function isSymbolObject(value: unknown): boolean {
	return typeof value === "object" && instanceOfGlobal(value, "Symbol");
}

export function isBoxedPrimitive(value: unknown): boolean {
	return (
		isNumberObject(value) ||
		isStringObject(value) ||
		isBooleanObject(value) ||
		isBigIntObject(value) ||
		isSymbolObject(value)
	);
}

/** Module namespace objects: the module objects `import * as ns` binds. */
export function isModuleNamespaceObject(value: unknown): boolean {
	return builtins.isinstance(value, ModuleType);
}

export { isProxy, isWeakMap, isWeakSet };

export function isExternal(_value: unknown): boolean {
	return false;
}

export function isKeyObject(_value: unknown): boolean {
	return false;
}

export function isCryptoKey(_value: unknown): boolean {
	return false;
}

export default {
	isArgumentsObject,
	isArrayBuffer,
	isAsyncFunction,
	isBigIntObject,
	isBooleanObject,
	isDate,
	isExternal,
	isGeneratorFunction,
	isGeneratorObject,
	isMap,
	isMapIterator,
	isModuleNamespaceObject,
	isNativeError,
	isNumberObject,
	isPromise,
	isProxy,
	isRegExp,
	isSet,
	isSetIterator,
	isSharedArrayBuffer,
	isStringObject,
	isSymbolObject,
	isWeakMap,
	isWeakSet,
	isAnyArrayBuffer,
	isBoxedPrimitive,
	isArrayBufferView,
	isDataView,
	isTypedArray,
	isUint8Array,
	isUint8ClampedArray,
	isUint16Array,
	isUint32Array,
	isInt8Array,
	isInt16Array,
	isInt32Array,
	isFloat16Array,
	isFloat32Array,
	isFloat64Array,
	isBigInt64Array,
	isBigUint64Array,
	isKeyObject,
	isCryptoKey,
};
