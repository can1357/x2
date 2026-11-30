// internal:crypto/cipher — node:crypto's Cipheriv and Decipheriv, getCiphers() and
// getCipherInfo(), over libcrypto's EVP ciphers (internal:openssl's `cipher*` natives).
//
// Ported from Node.js lib/internal/crypto/cipher.js; the native side follows
// src/crypto/crypto_cipher.cc with Node 26's authentication tag rules, and reports failures
// as status numbers this module turns into Node's errors. Secret keys are byte sources
// (string, ArrayBuffer, Buffer, TypedArray, DataView): x2 has no secret KeyObject.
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

import * as openssl from "internal:openssl";
import { Buffer } from "node:buffer";
import { StringDecoder, normalizeEncoding as decoderEncoding } from "node:string_decoder";
import { codedError, invalidArgType, invalidArgValue, unknownEncoding } from "internal:errors";
import { validateInt32, validateObject, validateString } from "internal:validators";
import { LazyTransform } from "internal:streams/lazy-transform";
import { getArrayBufferOrView, getStringOption, isArrayBufferView, normalizeEncoding, prepareSecretKey } from "internal:crypto/util";
import { ObjectDefineProperty, ObjectSetPrototypeOf } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const kHandle = Symbol("kHandle");
const noIv = new Uint8Array(0);

// The native statuses (crates/vm/src/js_runtime/openssl/cipher.rs); positive ones are
// libcrypto error codes.
const UNKNOWN_CIPHER = -1;
const INVALID_IV = -2;
const INVALID_KEYLEN = -3;
const AUTH_TAG_REQUIRED = -4;
const INVALID_AUTH_TAG = -5;
const INVALID_MESSAGELEN = -6;
const MISSING_PLAINTEXT_LENGTH = -7;
const INVALID_STATE = -8;
const UNSUPPORTED_STATE = -9;
const AUTH_FAILED = -10;
const UPDATE_FAILED = -11;
const INIT_FAILED = -12;

/** A libcrypto error, decorated the way Node's `ThrowCryptoError` does. */
function opensslError(code: number): Error {
	const info: Dynamic = openssl.errorInfo(code);
	const err: Dynamic = new Error(info.message);
	if (info.library !== undefined) err.library = info.library;
	if (info.reason !== undefined) {
		err.reason = info.reason;
		err.code = info.code;
	}
	return err;
}

/** The error for a native status; `tagLength` names the offending tag length, `cipher` the cipher. */
function statusError(status: number, cipher?: string, tagLength?: number): Error {
	if (status > 0) return opensslError(status);
	switch (status) {
		case UNKNOWN_CIPHER:
			return codedError("ERR_CRYPTO_UNKNOWN_CIPHER", "Unknown cipher");
		case INVALID_IV:
			return codedError("ERR_CRYPTO_INVALID_IV", "Invalid initialization vector", TypeError);
		case INVALID_KEYLEN:
			return codedError("ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length", RangeError);
		case AUTH_TAG_REQUIRED:
			return codedError("ERR_CRYPTO_INVALID_AUTH_TAG", `authTagLength required for ${cipher}`, TypeError);
		case INVALID_AUTH_TAG:
			return codedError("ERR_CRYPTO_INVALID_AUTH_TAG", `Invalid authentication tag length: ${tagLength}`, TypeError);
		case INVALID_MESSAGELEN:
			return codedError("ERR_CRYPTO_INVALID_MESSAGELEN", "Invalid message length", RangeError);
		case MISSING_PLAINTEXT_LENGTH:
			return codedError("ERR_MISSING_ARGS", "options.plaintextLength required for CCM mode with AAD", TypeError);
		case INVALID_STATE:
			return codedError("ERR_CRYPTO_INVALID_STATE", "Invalid state");
		case UNSUPPORTED_STATE:
			return new Error("Unsupported state");
		case AUTH_FAILED:
			return new Error("Unsupported state or unable to authenticate data");
		case UPDATE_FAILED:
			return new Error("Trying to add data in unsupported state");
		case INIT_FAILED:
			return new Error("Failed to initialize cipher");
		default:
			return new Error(`internal:openssl: unexpected cipher status ${status}`);
	}
}

function invalidState(operation: string): Error {
	return codedError("ERR_CRYPTO_INVALID_STATE", `Invalid state for operation ${operation}`);
}

/** Native output as a Buffer over the same memory. */
function toBuffer(bytes: Uint8Array): Buffer {
	return Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength);
}

/** The handle's output for `data` (a string decoded with `encoding`, or a view). */
function handleUpdate(handle: Dynamic, data: Dynamic, encoding: unknown): Buffer {
	const bytes = typeof data === "string" ? Buffer.from(data, (normalizeEncoding(encoding) ?? "utf8") as BufferEncoding) : data;
	const result = openssl.cipherUpdate(handle, bytes);
	if (typeof result === "number") throw statusError(result);
	return toBuffer(result);
}

function handleFinal(handle: Dynamic): Buffer {
	const result = openssl.cipherFinal(handle);
	if (typeof result === "number") throw statusError(result);
	return toBuffer(result);
}

function getDecoder(decoder: StringDecoder | null, encoding: unknown): StringDecoder {
	const normalized = decoderEncoding(encoding);
	decoder ||= new StringDecoder(encoding as string);
	if (decoder.encoding !== normalized) {
		if (normalized === undefined) throw unknownEncoding(encoding);
		throw codedError(
			"ERR_INTERNAL_ASSERTION",
			"Cannot change encoding\nThis is caused by either a bug in Node.js or incorrect usage of Node.js internals.\n" +
				"Please open an issue with this stack trace at https://github.com/nodejs/node/issues\n",
		);
	}
	return decoder;
}

/** An optional uint32 option, `-1` when absent. */
function getUIntOption(options: Dynamic, key: string): number {
	let value: Dynamic;
	if (options && (value = options[key]) != null) {
		if (value >>> 0 !== value) throw invalidArgValue(`options.${key}`, value);
		return value;
	}
	return -1;
}

function createCipherWithIV(self: Dynamic, cipher: unknown, key: unknown, options: Dynamic, isEncrypt: boolean, iv: unknown): void {
	validateString(cipher, "cipher");
	const encoding = getStringOption(options, "encoding");
	const keyBytes = prepareSecretKey(key, encoding);
	const ivBytes = iv === null ? noIv : getArrayBufferOrView(iv, "iv");
	const authTagLength = getUIntOption(options, "authTagLength");
	const handle = openssl.cipherNew(!isEncrypt, cipher, keyBytes, ivBytes, authTagLength);
	if (typeof handle === "number") throw statusError(handle, cipher, authTagLength);
	self[kHandle] = handle;
	self._decoder = null;
	Reflect.apply(LazyTransform, self, [options]);
}

function _transform(this: Dynamic, chunk: unknown, encoding: unknown, callback: () => void): void {
	this.push(handleUpdate(this[kHandle], chunk, encoding));
	callback();
}

function _flush(this: Dynamic, callback: (error?: unknown) => void): void {
	try {
		this.push(handleFinal(this[kHandle]));
	} catch (e) {
		callback(e);
		return;
	}
	callback();
}

function update(this: Dynamic, data: unknown, inputEncoding?: unknown, outputEncoding?: unknown): Buffer | string {
	if (typeof data === "string") {
		if (normalizeEncoding(inputEncoding) === "hex" && data.length % 2 !== 0) {
			throw invalidArgValue("encoding", inputEncoding, `is invalid for data of length ${data.length}`);
		}
	} else if (!isArrayBufferView(data)) {
		throw invalidArgType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
	}
	const ret = handleUpdate(this[kHandle], data, inputEncoding);
	if (outputEncoding && outputEncoding !== "buffer") {
		this._decoder = getDecoder(this._decoder, outputEncoding);
		return this._decoder.write(ret);
	}
	return ret;
}

function final(this: Dynamic, outputEncoding?: unknown): Buffer | string {
	const ret = handleFinal(this[kHandle]);
	if (outputEncoding && outputEncoding !== "buffer") {
		this._decoder = getDecoder(this._decoder, outputEncoding);
		return this._decoder.end(ret);
	}
	return ret;
}

function setAutoPadding(this: Dynamic, ap?: unknown): Dynamic {
	if (!openssl.cipherSetAutoPadding(this[kHandle], !!ap)) throw invalidState("setAutoPadding");
	return this;
}

function getAuthTag(this: Dynamic): Buffer {
	const ret = openssl.cipherGetAuthTag(this[kHandle]);
	if (ret === undefined) throw invalidState("getAuthTag");
	return toBuffer(ret);
}

function setAuthTag(this: Dynamic, tagbuf: unknown, encoding?: string): Dynamic {
	const tag = getArrayBufferOrView(tagbuf, "buffer", encoding);
	const result = openssl.cipherSetAuthTag(this[kHandle], tag);
	if (result === false) throw invalidState("setAuthTag");
	if (typeof result === "number") throw statusError(result, undefined, tag.byteLength);
	return this;
}

function setAAD(this: Dynamic, aadbuf: unknown, options?: unknown): Dynamic {
	const encoding = getStringOption(options, "encoding");
	const plaintextLength = getUIntOption(options, "plaintextLength");
	const aad = getArrayBufferOrView(aadbuf, "aadbuf", encoding);
	const result = openssl.cipherSetAAD(this[kHandle], aad, plaintextLength);
	if (result === false) throw invalidState("setAAD");
	if (typeof result === "number") throw statusError(result);
	return this;
}

/** The Cipheriv/Decipheriv constructor signature, callable with or without `new`. */
export interface CipherConstructor {
	new (cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic;
	(cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic;
	prototype: Dynamic;
}

// Node defines both classes with the legacy function syntax, so they can be called without `new`.
function CipherivImpl(this: Dynamic, cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic {
	if (!(this instanceof CipherivImpl)) return new (CipherivImpl as Dynamic)(cipher, key, iv, options);
	createCipherWithIV(this, cipher, key, options, true, iv);
}

function DecipherivImpl(this: Dynamic, cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic {
	if (!(this instanceof DecipherivImpl)) return new (DecipherivImpl as Dynamic)(cipher, key, iv, options);
	createCipherWithIV(this, cipher, key, options, false, iv);
}

ObjectDefineProperty(CipherivImpl, "name", { value: "Cipheriv" });
ObjectDefineProperty(DecipherivImpl, "name", { value: "Decipheriv" });

for (let index = 0, items = [CipherivImpl, DecipherivImpl]; index < items.length; index++) {
	const constructor = items[index];
	ObjectSetPrototypeOf(constructor.prototype, LazyTransform.prototype);
	ObjectSetPrototypeOf(constructor, LazyTransform);
	const proto: Dynamic = constructor.prototype;
	proto._transform = _transform;
	proto._flush = _flush;
	proto.update = update;
	proto.final = final;
	proto.setAutoPadding = setAutoPadding;
	if (constructor === CipherivImpl) proto.getAuthTag = getAuthTag;
	else proto.setAuthTag = setAuthTag;
	proto.setAAD = setAAD;
}

/** `crypto.Cipheriv`. */
export const Cipheriv = CipherivImpl as unknown as CipherConstructor;
/** `crypto.Decipheriv`. */
export const Decipheriv = DecipherivImpl as unknown as CipherConstructor;

export function createCipheriv(cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic {
	return new Cipheriv(cipher, key, iv, options);
}

export function createDecipheriv(cipher: unknown, key: unknown, iv: unknown, options?: unknown): Dynamic {
	return new Decipheriv(cipher, key, iv, options);
}

let cipherNames: string[] | undefined;

/** libcrypto's cipher names and aliases, case-folded and deduplicated (Node's `filterDuplicateStrings`). */
export function getCiphers(): string[] {
	if (cipherNames === undefined) {
		const byKey = new Map<string, string>();
		for (const name of openssl.cipherNames() as string[]) byKey.set(name.toLowerCase(), name);
		cipherNames = [...byKey.values()].sort();
	}
	return cipherNames.slice();
}

export function getCipherInfo(nameOrNid: unknown, options?: Dynamic): Dynamic {
	if (typeof nameOrNid !== "string" && typeof nameOrNid !== "number") {
		throw invalidArgType("nameOrNid", ["string", "number"], nameOrNid);
	}
	if (typeof nameOrNid === "number") validateInt32(nameOrNid, "nameOrNid");
	let keyLength: Dynamic;
	let ivLength: Dynamic;
	if (options !== undefined) {
		validateObject(options, "options");
		({ keyLength, ivLength } = options);
		if (keyLength !== undefined) validateInt32(keyLength, "options.keyLength");
		if (ivLength !== undefined) validateInt32(ivLength, "options.ivLength");
	}
	const info: Dynamic = openssl.cipherInfo(nameOrNid, keyLength, ivLength);
	if (info === undefined) return undefined;
	// Node's object: a null prototype, its fields in this order.
	const ret: Dynamic = Object.create(null);
	if (info.mode !== undefined) ret.mode = info.mode;
	ret.name = info.name.toLowerCase();
	ret.nid = info.nid;
	ret.keyLength = info.keyLength;
	if (info.blockSize !== undefined) ret.blockSize = info.blockSize;
	if (info.ivLength !== undefined) ret.ivLength = info.ivLength;
	return ret;
}

export default { Cipheriv, Decipheriv, createCipheriv, createDecipheriv, getCiphers, getCipherInfo };
