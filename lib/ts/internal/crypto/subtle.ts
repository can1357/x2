// internal:crypto/subtle — Web Crypto's `SubtleCrypto` and `CryptoKey` for what Python's
// hashlib backs: SHA-1/256/384/512 digests and HMAC keys (generated, imported and exported as
// raw bytes or JWK, signing and verifying). Every other algorithm rejects with
// `NotSupportedError`, as does every other operation (`encrypt`, `deriveBits`, `wrapKey`, …).
//
// Argument checks and errors follow Node.js lib/internal/crypto/webcrypto.js and mac.js.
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

import * as hashlibNative from "py:_hashlib";
import { Buffer } from "node:buffer";
import { hmacDigest, newPythonHash } from "internal:crypto/hash";
import { randomBytes } from "internal:crypto/random";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** The digests, by their Web Crypto name: hashlib's name, the HMAC block size in bits, and
 * the JWK `alg` of an HMAC key over them. */
const HASHES: Record<string, { python: string; block: number; jwk: string }> = {
	"SHA-1": { python: "sha1", block: 512, jwk: "HS1" },
	"SHA-256": { python: "sha256", block: 512, jwk: "HS256" },
	"SHA-384": { python: "sha384", block: 1024, jwk: "HS384" },
	"SHA-512": { python: "sha512", block: 1024, jwk: "HS512" },
};

/** Web Crypto algorithms x2 does not implement, by upper-case name, to tell them from unknown ones. */
const UNIMPLEMENTED = new Set([
	"RSASSA-PKCS1-V1_5", "RSA-PSS", "RSA-OAEP", "ECDSA", "ECDH", "ED25519", "ED448", "X25519", "X448",
	"AES-CTR", "AES-CBC", "AES-GCM", "AES-KW", "AES-OCB", "CHACHA20-POLY1305", "HKDF", "PBKDF2", "ARGON2ID",
]);

const HMAC_USAGES = new Set(["sign", "verify"]);

const kConstruct = Symbol("CryptoKey.construct");

/** An HMAC key's algorithm dictionary. */
type HmacAlgorithm = { name: "HMAC"; length: number; hash: { name: string } };

function domException(message: string, name: string): DOMException {
	return new DOMException(message, name);
}

/** `dictionary[key]` for an algorithm dictionary; `undefined` for a string algorithm. */
function member(dictionary: unknown, key: string): unknown {
	return typeof dictionary === "object" && dictionary !== null ? Reflect.get(dictionary, key) : undefined;
}

/** The `NotSupportedError` for `algorithm`, which x2 lacks or nobody defines. */
function unsupported(algorithm: unknown): DOMException {
	const name = typeof algorithm === "string" ? algorithm : member(algorithm, "name");
	const known = typeof name === "string" && UNIMPLEMENTED.has(name.toUpperCase());
	return domException(known ? `${name} is not supported by x2` : "Unrecognized algorithm name", "NotSupportedError");
}

/** The algorithm's canonical name among `supported`.
 * @throws {TypeError} When `algorithm` is neither a string nor a dictionary with a `name`.
 * @throws {DOMException} `NotSupportedError` for any other algorithm. */
function algorithmName(algorithm: unknown, supported: readonly string[]): string {
	const name = typeof algorithm === "string" ? algorithm : member(algorithm, "name");
	if (typeof name !== "string") {
		throw new TypeError("Failed to normalize algorithm: 'name' is required in 'Algorithm'");
	}
	const upper = name.toUpperCase();
	const found = supported.find((candidate) => candidate.toUpperCase() === upper);
	if (found === undefined) throw unsupported(algorithm);
	return found;
}

/** The SHA digest an HMAC dictionary names in `hash`.
 * @throws {TypeError} When `hash` is missing. */
function hashName(algorithm: unknown, method: string): string {
	const hash = member(algorithm, "hash");
	if (hash === undefined) {
		throw new TypeError(`Failed to execute '${method}' on 'SubtleCrypto': 'hash' is required in 'HmacImportParams'`);
	}
	return algorithmName(hash, Object.keys(HASHES));
}

/** `data` (an ArrayBuffer or a view) as bytes.
 * @throws {TypeError} For anything else. */
function bufferSource(data: unknown, method: string, position: string): Uint8Array {
	if (data instanceof ArrayBuffer || (typeof SharedArrayBuffer === "function" && data instanceof SharedArrayBuffer)) return new Uint8Array(data);
	if (ArrayBuffer.isView(data)) return new Uint8Array(data.buffer, data.byteOffset, data.byteLength);
	throw new TypeError(`Failed to execute '${method}' on 'SubtleCrypto': ${position} argument is not instance of ArrayBuffer, Buffer, TypedArray, or DataView.`);
}

/** A copy of `bytes` in a fresh ArrayBuffer. */
function arrayBuffer(bytes: Uint8Array): ArrayBuffer {
	return bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength) as ArrayBuffer;
}

/** Checks the usages requested for an HMAC key.
 * @throws {DOMException} `SyntaxError` for a usage HMAC keys lack, or none when `required`. */
function hmacUsages(usages: unknown, required: boolean): string[] {
	const list = [...(usages as Iterable<unknown>)].map(String);
	for (const usage of list) {
		if (!HMAC_USAGES.has(usage)) throw domException("Unsupported key usage for an HMAC key", "SyntaxError");
	}
	if (required && list.length === 0) throw domException("Usages cannot be empty when creating a key.", "SyntaxError");
	return [...new Set(list)];
}

/** A key, secret or not, as `SubtleCrypto` hands it out; only `SubtleCrypto` creates one. */
export class CryptoKey {
	#algorithm: HmacAlgorithm;
	#extractable: boolean;
	#usages: string[];
	#material: Uint8Array;

	constructor(token: symbol, algorithm: HmacAlgorithm, extractable: boolean, usages: string[], material: Uint8Array) {
		if (token !== kConstruct) throw new TypeError("Illegal constructor");
		this.#algorithm = algorithm;
		this.#extractable = extractable;
		this.#usages = usages;
		this.#material = material;
	}

	get type(): string { return "secret"; }
	get extractable(): boolean { return this.#extractable; }
	get algorithm(): HmacAlgorithm { return this.#algorithm; }
	get usages(): string[] { return this.#usages; }
	get [Symbol.toStringTag](): string { return "CryptoKey"; }

	/** The key bytes of `key`, after checking it may do `usage` with `algorithm`.
	 * @throws {DOMException} `InvalidAccessError` otherwise. */
	static material(key: unknown, algorithm: string, usage: string): Uint8Array {
		if (!(key instanceof CryptoKey)) throw new TypeError("The \"key\" argument must be an instance of CryptoKey.");
		if (key.#algorithm.name !== algorithm) throw domException("The requested operation is not valid for the provided key", "InvalidAccessError");
		if (!key.#usages.includes(usage)) throw domException(`Unable to use this key to ${usage}`, "InvalidAccessError");
		return key.#material;
	}

	/** The key bytes of `key` for export.
	 * @throws {DOMException} `InvalidAccessError` when it is not extractable. */
	static exportable(key: unknown): Uint8Array {
		if (!(key instanceof CryptoKey)) throw new TypeError("The \"key\" argument must be an instance of CryptoKey.");
		if (!key.#extractable) throw domException("key is not extractable", "InvalidAccessError");
		return key.#material;
	}
}

/** An HMAC key over `material`, whose length must match an explicit `algorithm.length`. */
function hmacKey(algorithm: unknown, hash: string, material: Uint8Array, extractable: boolean, usages: string[]): CryptoKey {
	const bits = material.length * 8;
	if (bits === 0) throw domException("Zero-length key is not supported", "DataError");
	const length = member(algorithm, "length");
	if (length !== undefined && Number(length) !== bits) throw domException("Invalid key length", "DataError");
	return new CryptoKey(kConstruct, { name: "HMAC", length: bits, hash: { name: hash } }, Boolean(extractable), usages, material);
}

/** The bytes of a JWK `oct` key for HMAC over `hash`.
 * @throws {DOMException} `DataError` for another key type, a mismatched `alg`, or `ext: false` with `extractable`. */
function jwkMaterial(jwk: Dynamic, hash: string, extractable: boolean): Uint8Array {
	if (jwk === null || typeof jwk !== "object") throw new TypeError("The \"keyData\" argument must be of type object.");
	if (jwk.kty !== "oct") throw domException("Invalid JWK \"kty\" Parameter", "DataError");
	if (typeof jwk.k !== "string") throw domException("Invalid keyData", "DataError");
	if (jwk.alg !== undefined && jwk.alg !== HASHES[hash].jwk) throw domException("JWK \"alg\" does not match the requested algorithm", "DataError");
	if (jwk.ext === false && extractable) throw domException("JWK \"ext\" Parameter and extractable mismatch", "DataError");
	return new Uint8Array(Buffer.from(jwk.k, "base64url"));
}

/** Web Crypto's `SubtleCrypto` (see the module notes); `crypto.subtle` is the only instance. */
export class SubtleCrypto {
	constructor(token?: unknown) {
		if (token !== kConstruct) throw new TypeError("Illegal constructor");
	}

	get [Symbol.toStringTag](): string { return "SubtleCrypto"; }

	async digest(algorithm: unknown, data: unknown): Promise<ArrayBuffer> {
		const name = algorithmName(algorithm, Object.keys(HASHES));
		const bytes = bufferSource(data, "digest", "2nd");
		const hash = newPythonHash(HASHES[name].python);
		hash.update(bytes);
		return arrayBuffer(new Uint8Array(hash.digest()));
	}

	async generateKey(algorithm: unknown, extractable: boolean, usages: Iterable<string>): Promise<CryptoKey> {
		algorithmName(algorithm, ["HMAC"]);
		const hash = hashName(algorithm, "generateKey");
		const allowed = hmacUsages(usages, true);
		const requested = member(algorithm, "length");
		const bits = requested === undefined ? HASHES[hash].block : Number(requested);
		if (!Number.isInteger(bits) || bits <= 0) throw domException("Invalid key length", "OperationError");
		const material = new Uint8Array(randomBytes(Math.ceil(bits / 8)) as Buffer);
		return new CryptoKey(kConstruct, { name: "HMAC", length: bits, hash: { name: hash } }, Boolean(extractable), allowed, material);
	}

	async importKey(format: string, keyData: unknown, algorithm: unknown, extractable: boolean, usages: Iterable<string>): Promise<CryptoKey> {
		algorithmName(algorithm, ["HMAC"]);
		const hash = hashName(algorithm, "importKey");
		const allowed = hmacUsages(usages, false);
		let material: Uint8Array;
		if (format === "raw") material = new Uint8Array(bufferSource(keyData, "importKey", "2nd"));
		else if (format === "jwk") material = jwkMaterial(keyData, hash, Boolean(extractable));
		else throw domException(`Unable to import HMAC key with format ${format}`, "NotSupportedError");
		return hmacKey(algorithm, hash, material, extractable, allowed);
	}

	async exportKey(format: string, key: CryptoKey): Promise<ArrayBuffer | JsonWebKey> {
		const material = CryptoKey.exportable(key);
		if (format === "raw") return arrayBuffer(material);
		if (format === "jwk") {
			return { key_ops: [...key.usages], ext: key.extractable, kty: "oct", k: Buffer.from(material).toString("base64url"), alg: HASHES[key.algorithm.hash.name].jwk };
		}
		throw domException(`Unable to export HMAC key with format ${format}`, "NotSupportedError");
	}

	async sign(algorithm: unknown, key: CryptoKey, data: unknown): Promise<ArrayBuffer> {
		const name = keyAlgorithm(algorithm);
		const material = CryptoKey.material(key, name, "sign");
		const bytes = bufferSource(data, "sign", "3rd");
		return arrayBuffer(hmacDigest(material, HASHES[key.algorithm.hash.name].python, bytes));
	}

	async verify(algorithm: unknown, key: CryptoKey, signature: unknown, data: unknown): Promise<boolean> {
		const name = keyAlgorithm(algorithm);
		const material = CryptoKey.material(key, name, "verify");
		const expected = bufferSource(signature, "verify", "3rd");
		const bytes = bufferSource(data, "verify", "4th");
		const actual = hmacDigest(material, HASHES[key.algorithm.hash.name].python, bytes);
		return actual.length === expected.length && hashlibNative.compare_digest(actual, expected);
	}

	async encrypt(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async decrypt(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async deriveBits(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async deriveKey(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async wrapKey(_format: unknown, _key: unknown, _wrappingKey: unknown, algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async unwrapKey(_format: unknown, _wrapped: unknown, _unwrappingKey: unknown, algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
}

/** The algorithm a key operation names: HMAC, or another Web Crypto algorithm, which no key
 * x2 makes can serve (so the key check rejects it as Node does for a mismatched key). */
function keyAlgorithm(algorithm: unknown): string {
	const name = typeof algorithm === "string" ? algorithm : member(algorithm, "name");
	if (typeof name === "string" && UNIMPLEMENTED.has(name.toUpperCase())) return name.toUpperCase();
	return algorithmName(algorithm, ["HMAC"]);
}

/** `crypto.subtle`. */
export const subtle = new SubtleCrypto(kConstruct);
