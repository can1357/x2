// internal:crypto/util — byte-source conversion, encoding names and the OpenSSL
// digest-name table shared by node:crypto's hash, HMAC and key-derivation APIs.
//
// Ported from Node.js lib/internal/crypto/util.js (getArrayBufferOrView,
// validateByteSource, toBuf), lib/internal/crypto/keys.js (prepareSecretKey),
// lib/internal/util.js (normalizeEncoding) and src/api/encoding.cc (ParseEncoding).
// Digest names follow OpenSSL 3's provider names (providers/implementations/include/
// prov/names.h) plus the legacy object names Node lists in `crypto.getHashes()`.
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

import { Buffer } from "node:buffer";
import { invalidArgType } from "internal:errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

export function isAnyArrayBuffer(value: unknown): value is ArrayBuffer {
	return value instanceof ArrayBuffer;
}

export function isArrayBufferView(value: unknown): value is ArrayBufferView {
	return ArrayBuffer.isView(value);
}

/** A Uint8Array over the bytes of an ArrayBuffer or ArrayBufferView, without copying. */
export function bytesOf(value: ArrayBuffer | ArrayBufferView): Uint8Array {
	if (value instanceof Uint8Array) return value;
	if (isAnyArrayBuffer(value)) return new Uint8Array(value);
	return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
}

/**
 * Node's `normalizeEncoding` (and the C++ `ParseEncoding` it mirrors): the canonical
 * Buffer encoding for a case-insensitive name, or `undefined` for anything else.
 */
export function normalizeEncoding(encoding: unknown): string | undefined {
	if (encoding === undefined || encoding === null || encoding === "") return "utf8";
	switch (`${encoding}`.toLowerCase()) {
		case "utf8":
		case "utf-8":
			return "utf8";
		case "ucs2":
		case "ucs-2":
		case "utf16le":
		case "utf-16le":
			return "utf16le";
		case "latin1":
		case "binary":
			return "latin1";
		case "base64":
			return "base64";
		case "base64url":
			return "base64url";
		case "hex":
			return "hex";
		case "ascii":
			return "ascii";
		default:
			return undefined;
	}
}

/** Encodes digest bytes the way Node's C++ `digest(encoding)` does: unknown encodings (and `buffer`) give a Buffer. */
export function encodeDigest(bytes: Buffer, outputEncoding: unknown): Buffer | string {
	if (!outputEncoding) return bytes;
	const encoding = normalizeEncoding(outputEncoding);
	return encoding === undefined ? bytes : bytes.toString(encoding);
}

/** `toBuf`: strings become Buffers in `encoding` (`buffer` meaning utf8); anything else is returned as is. */
export function toBuf(value: unknown, encoding?: string): unknown {
	if (typeof value === "string") return Buffer.from(value, encoding === "buffer" ? "utf8" : encoding);
	return value;
}

/** `getArrayBufferOrView`: the bytes of a string, ArrayBuffer or ArrayBufferView argument. */
export function getArrayBufferOrView(value: unknown, name: string, encoding?: string): Uint8Array {
	if (isAnyArrayBuffer(value)) return new Uint8Array(value);
	if (typeof value === "string") return Buffer.from(value, encoding === "buffer" ? "utf8" : encoding);
	if (!isArrayBufferView(value)) throw invalidArgType(name, ["string", "ArrayBuffer", "Buffer", "TypedArray", "DataView"], value);
	return bytesOf(value);
}

/** `validateByteSource`: like `getArrayBufferOrView` (strings are utf8) with Node's other expected-type order. */
export function validateByteSource(value: unknown, name: string): Uint8Array {
	const converted = toBuf(value);
	if (isAnyArrayBuffer(converted) || isArrayBufferView(converted)) return bytesOf(converted);
	throw invalidArgType(name, ["string", "ArrayBuffer", "TypedArray", "DataView", "Buffer"], converted);
}

/** `getStringOption(options, key)`: an optional string-valued option. */
export function getStringOption(options: unknown, key: string): string | undefined {
	let value: Dynamic;
	if (options && (value = (options as Dynamic)[key]) != null && typeof value !== "string") {
		throw invalidArgType(`options.${key}`, "string", value);
	}
	return value ?? undefined;
}

/**
 * `prepareSecretKey(key, encoding, bufferOnly)` for byte keys. KeyObject and CryptoKey are
 * named in the error because Node accepts them; x2 has neither class.
 */
export function prepareSecretKey(key: unknown, encoding: string | undefined, bufferOnly = false): Uint8Array {
	if (isAnyArrayBuffer(key) || isArrayBufferView(key)) return bytesOf(key);
	if (typeof key === "string") return getArrayBufferOrView(key, "key", encoding);
	const expected = ["string", "ArrayBuffer", "Buffer", "TypedArray", "DataView"];
	if (!bufferOnly) expected.push("KeyObject", "CryptoKey");
	throw invalidArgType("key", expected, key);
}

/**
 * Digest names Node accepts (lower-cased; OpenSSL looks names up case-insensitively),
 * mapped to the Python `_hashlib` / `hashlib` constructor name.
 */
const digestNames: Record<string, string> = {
	md5: "md5",
	"ssl3-md5": "md5",
	"rsa-md5": "md5",
	md5withrsaencryption: "md5",
	"1.2.840.113549.2.5": "md5",
	"md5-sha1": "md5-sha1",
	sha1: "sha1",
	"sha-1": "sha1",
	"ssl3-sha1": "sha1",
	"rsa-sha1": "sha1",
	"rsa-sha1-2": "sha1",
	sha1withrsaencryption: "sha1",
	"1.3.14.3.2.26": "sha1",
	sha224: "sha224",
	"sha2-224": "sha224",
	"sha-224": "sha224",
	"rsa-sha224": "sha224",
	sha224withrsaencryption: "sha224",
	"2.16.840.1.101.3.4.2.4": "sha224",
	sha256: "sha256",
	"sha2-256": "sha256",
	"sha-256": "sha256",
	"rsa-sha256": "sha256",
	sha256withrsaencryption: "sha256",
	"2.16.840.1.101.3.4.2.1": "sha256",
	sha384: "sha384",
	"sha2-384": "sha384",
	"sha-384": "sha384",
	"rsa-sha384": "sha384",
	sha384withrsaencryption: "sha384",
	"2.16.840.1.101.3.4.2.2": "sha384",
	sha512: "sha512",
	"sha2-512": "sha512",
	"sha-512": "sha512",
	"rsa-sha512": "sha512",
	sha512withrsaencryption: "sha512",
	"2.16.840.1.101.3.4.2.3": "sha512",
	"sha512-224": "sha512_224",
	"sha2-512/224": "sha512_224",
	"sha-512/224": "sha512_224",
	"rsa-sha512/224": "sha512_224",
	"sha512-224withrsaencryption": "sha512_224",
	"2.16.840.1.101.3.4.2.5": "sha512_224",
	"sha512-256": "sha512_256",
	"sha2-512/256": "sha512_256",
	"sha-512/256": "sha512_256",
	"rsa-sha512/256": "sha512_256",
	"sha512-256withrsaencryption": "sha512_256",
	"2.16.840.1.101.3.4.2.6": "sha512_256",
	"sha3-224": "sha3_224",
	"rsa-sha3-224": "sha3_224",
	"id-rsassa-pkcs1-v1_5-with-sha3-224": "sha3_224",
	"2.16.840.1.101.3.4.2.7": "sha3_224",
	"sha3-256": "sha3_256",
	"rsa-sha3-256": "sha3_256",
	"id-rsassa-pkcs1-v1_5-with-sha3-256": "sha3_256",
	"2.16.840.1.101.3.4.2.8": "sha3_256",
	"sha3-384": "sha3_384",
	"rsa-sha3-384": "sha3_384",
	"id-rsassa-pkcs1-v1_5-with-sha3-384": "sha3_384",
	"2.16.840.1.101.3.4.2.9": "sha3_384",
	"sha3-512": "sha3_512",
	"rsa-sha3-512": "sha3_512",
	"id-rsassa-pkcs1-v1_5-with-sha3-512": "sha3_512",
	"2.16.840.1.101.3.4.2.10": "sha3_512",
	shake128: "shake_128",
	"shake-128": "shake_128",
	"2.16.840.1.101.3.4.2.11": "shake_128",
	shake256: "shake_256",
	"shake-256": "shake_256",
	"2.16.840.1.101.3.4.2.12": "shake_256",
	sm3: "sm3",
	"rsa-sm3": "sm3",
	sm3withrsaencryption: "sm3",
	"1.2.156.10197.1.401": "sm3",
	blake2b512: "blake2b",
	"blake2b-512": "blake2b",
	"1.3.6.1.4.1.1722.12.2.1.16": "blake2b",
	blake2s256: "blake2s",
	"blake2s-256": "blake2s",
	"1.3.6.1.4.1.1722.12.2.2.8": "blake2s",
	ripemd160: "ripemd160",
	"ripemd-160": "ripemd160",
	ripemd: "ripemd160",
	rmd160: "ripemd160",
	"rsa-ripemd160": "ripemd160",
	ripemd160withrsa: "ripemd160",
	"1.3.36.3.2.1": "ripemd160",
};

/** Names OpenSSL knows but serves only from its legacy provider, which Node does not load. */
const legacyDigestNames: Record<string, true> = {
	md4: true,
	"rsa-md4": true,
	md4withrsaencryption: true,
	mdc2: true,
	"rsa-mdc2": true,
	mdc2withrsa: true,
	whirlpool: true,
};

/** The names `crypto.getHashes()` lists, in Node's (code-unit) order. */
export const nodeHashNames: readonly string[] = [
	"RSA-MD5",
	"RSA-RIPEMD160",
	"RSA-SHA1",
	"RSA-SHA1-2",
	"RSA-SHA224",
	"RSA-SHA256",
	"RSA-SHA3-224",
	"RSA-SHA3-256",
	"RSA-SHA3-384",
	"RSA-SHA3-512",
	"RSA-SHA384",
	"RSA-SHA512",
	"RSA-SHA512/224",
	"RSA-SHA512/256",
	"RSA-SM3",
	"blake2b512",
	"blake2s256",
	"id-rsassa-pkcs1-v1_5-with-sha3-224",
	"id-rsassa-pkcs1-v1_5-with-sha3-256",
	"id-rsassa-pkcs1-v1_5-with-sha3-384",
	"id-rsassa-pkcs1-v1_5-with-sha3-512",
	"md5",
	"md5-sha1",
	"md5WithRSAEncryption",
	"ripemd",
	"ripemd160",
	"ripemd160WithRSA",
	"rmd160",
	"sha1",
	"sha1WithRSAEncryption",
	"sha224",
	"sha224WithRSAEncryption",
	"sha256",
	"sha256WithRSAEncryption",
	"sha3-224",
	"sha3-256",
	"sha3-384",
	"sha3-512",
	"sha384",
	"sha384WithRSAEncryption",
	"sha512",
	"sha512-224",
	"sha512-224WithRSAEncryption",
	"sha512-256",
	"sha512-256WithRSAEncryption",
	"sha512WithRSAEncryption",
	"shake128",
	"shake256",
	"sm3",
	"sm3WithRSAEncryption",
	"ssl3-md5",
	"ssl3-sha1",
];

/**
 * Resolves a Node digest name: the Python hash name, `"legacy"` for digests that
 * exist only in OpenSSL's unloaded legacy provider, or `undefined` when unknown.
 */
export function resolveDigest(name: string): string | undefined {
	// Names usually come lowercase already: no new string for them.
	if (Object.hasOwn(digestNames, name)) return digestNames[name];
	const lower = name.toLowerCase();
	if (Object.hasOwn(digestNames, lower)) return digestNames[lower];
	return Object.hasOwn(legacyDigestNames, lower) ? "legacy" : undefined;
}

/** The Python name of an extendable-output function, which has no fixed digest length. */
export function isXof(pythonName: string): boolean {
	return pythonName === "shake_128" || pythonName === "shake_256";
}

/** The `ERR_OSSL_EVP_UNSUPPORTED` error OpenSSL 3 raises for a legacy-provider digest. */
export function opensslUnsupported(): Error {
	const err: Dynamic = new Error("error:0308010C:digital envelope routines::unsupported");
	err.opensslErrorStack = [
		"error:03000086:digital envelope routines::initialization error",
		"error:0308010C:digital envelope routines::unsupported",
	];
	err.library = "digital envelope routines";
	err.reason = "unsupported";
	err.code = "ERR_OSSL_EVP_UNSUPPORTED";
	return err;
}

export default {
	isAnyArrayBuffer,
	isArrayBufferView,
	bytesOf,
	normalizeEncoding,
	encodeDigest,
	toBuf,
	getArrayBufferOrView,
	validateByteSource,
	getStringOption,
	prepareSecretKey,
	nodeHashNames,
	resolveDigest,
	isXof,
	opensslUnsupported,
};
