// node:util/types — test runtime brands, never a user-visible prototype or toStringTag.
// CryptoKey is a self-hosted class loaded lazily rather than a native runtime kind.
import * as native from "internal:types";

export const {
	isArgumentsObject, isArrayBuffer, isAsyncFunction, isBigIntObject, isBooleanObject,
	isDate, isExternal, isGeneratorFunction, isGeneratorObject, isMap, isMapIterator,
	isModuleNamespaceObject, isNativeError, isNumberObject, isPromise, isProxy, isRegExp,
	isSet, isSetIterator, isSharedArrayBuffer, isStringObject, isSymbolObject, isWeakMap,
	isWeakSet, isAnyArrayBuffer, isBoxedPrimitive, isArrayBufferView, isDataView, isTypedArray,
	isUint8Array, isUint8ClampedArray, isUint16Array, isUint32Array, isInt8Array, isInt16Array,
	isInt32Array, isFloat16Array, isFloat32Array, isFloat64Array, isBigInt64Array, isBigUint64Array,
	isKeyObject,
} = native;

export function isCryptoKey(value: unknown): boolean {
	return value instanceof globalThis.CryptoKey;
}

export default {
	isArgumentsObject, isArrayBuffer, isAsyncFunction, isBigIntObject, isBooleanObject,
	isDate, isExternal, isGeneratorFunction, isGeneratorObject, isMap, isMapIterator,
	isModuleNamespaceObject, isNativeError, isNumberObject, isPromise, isProxy, isRegExp,
	isSet, isSetIterator, isSharedArrayBuffer, isStringObject, isSymbolObject, isWeakMap,
	isWeakSet, isAnyArrayBuffer, isBoxedPrimitive, isArrayBufferView, isDataView, isTypedArray,
	isUint8Array, isUint8ClampedArray, isUint16Array, isUint32Array, isInt8Array, isInt16Array,
	isInt32Array, isFloat16Array, isFloat32Array, isFloat64Array, isBigInt64Array, isBigUint64Array,
	isKeyObject, isCryptoKey,
};
