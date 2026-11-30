// internal:crypto/subtle — Web Crypto's `SubtleCrypto` and `CryptoKey`: SHA-1/256/384/512
// digests, HMAC keys over them, AES (GCM, CBC, CTR, KW) and RSA (RSASSA-PKCS1-v1_5, RSA-PSS,
// RSA-OAEP). The digests and HMAC run over Python's `hashlib`; AES and RSA run over libcrypto
// through `internal:openssl`. Every other algorithm rejects with `NotSupportedError`, and so
// does every operation this module does not implement (`deriveBits`, `deriveKey`, `ECDSA`, …).
//
// Argument checks and errors follow Node.js lib/internal/crypto/webcrypto.js and its
// `aes.js`, `rsa.js`, `hmac.js` and `mac.js`.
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
import * as openssl from "internal:openssl";
import { Buffer } from "node:buffer";
import { hmacDigest, newPythonHash } from "internal:crypto/hash";
import { randomBytes } from "internal:crypto/random";
import { SafeSetOf } from "internal:primordials";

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

/** The RSA JWK `alg` per digest and algorithm name. */
const RSA_JWK_ALG: Record<string, Record<string, string>> = {
	"SHA-1": { "RSASSA-PKCS1-v1_5": "RS1", "RSA-PSS": "PS1", "RSA-OAEP": "RSA-OAEP" },
	"SHA-256": { "RSASSA-PKCS1-v1_5": "RS256", "RSA-PSS": "PS256", "RSA-OAEP": "RSA-OAEP-256" },
	"SHA-384": { "RSASSA-PKCS1-v1_5": "RS384", "RSA-PSS": "PS384", "RSA-OAEP": "RSA-OAEP-384" },
	"SHA-512": { "RSASSA-PKCS1-v1_5": "RS512", "RSA-PSS": "PS512", "RSA-OAEP": "RSA-OAEP-512" },
};

/** The AES JWK `alg` per algorithm name and key length in bits. */
const AES_JWK_ALG: Record<string, Record<number, string>> = {
	"AES-GCM": { 128: "A128GCM", 192: "A192GCM", 256: "A256GCM" },
	"AES-CBC": { 128: "A128CBC", 192: "A192CBC", 256: "A256CBC" },
	"AES-CTR": { 128: "A128CTR", 192: "A192CTR", 256: "A256CTR" },
	"AES-KW": { 128: "A128KW", 192: "A192KW", 256: "A256KW" },
};

/** The AES key lengths Web Crypto allows, in bits. */
const AES_LENGTHS = [128, 192, 256];

/** The AES-GCM tag lengths Web Crypto allows, in bits. */
const GCM_TAG_LENGTHS = [32, 64, 96, 104, 112, 120, 128];

/** The algorithm names this module implements, per operation. */
const KEY_ALGORITHMS = ["HMAC", "AES-GCM", "AES-CBC", "AES-CTR", "AES-KW", "RSASSA-PKCS1-v1_5", "RSA-PSS", "RSA-OAEP"];
const AES_ALGORITHMS = ["AES-GCM", "AES-CBC", "AES-CTR", "AES-KW"];
const SIGN_ALGORITHMS = ["HMAC", "RSASSA-PKCS1-v1_5", "RSA-PSS"];
const ENCRYPT_ALGORITHMS = ["AES-GCM", "AES-CBC", "AES-CTR", "RSA-OAEP"];
const WRAP_ALGORITHMS = ["AES-GCM", "AES-CBC", "AES-CTR", "AES-KW", "RSA-OAEP"];

/** The key usages each algorithm allows, and the subsets its public and private halves allow. */
const HMAC_USAGES = SafeSetOf(["sign", "verify"]);
const AES_USAGES = SafeSetOf(["encrypt", "decrypt", "wrapKey", "unwrapKey"]);
const AES_KW_USAGES = SafeSetOf(["wrapKey", "unwrapKey"]);
const RSA_SIGN_USAGES = SafeSetOf(["sign", "verify"]);
const RSA_SIGN_PRIVATE_USAGES = SafeSetOf(["sign"]);
const RSA_SIGN_PUBLIC_USAGES = SafeSetOf(["verify"]);
const RSA_OAEP_USAGES = SafeSetOf(["encrypt", "decrypt", "wrapKey", "unwrapKey"]);
const RSA_OAEP_PRIVATE_USAGES = SafeSetOf(["decrypt", "unwrapKey"]);
const RSA_OAEP_PUBLIC_USAGES = SafeSetOf(["encrypt", "wrapKey"]);

/** Web Crypto algorithms x2 does not implement, by upper-case name, to tell them from unknown ones. */
const UNIMPLEMENTED = SafeSetOf([
	"ECDSA", "ECDH", "ED25519", "ED448", "X25519", "X448", "AES-OCB", "CHACHA20-POLY1305", "HKDF", "PBKDF2", "ARGON2ID",
]);

const kConstruct = Symbol("CryptoKey.construct");

/** A key's kind, as `CryptoKey.type` reports it. */
type KeyType = "secret" | "public" | "private";

/** A key's algorithm dictionary: `{name, length}` for AES, `{name, modulusLength,
 * publicExponent, hash}` for RSA, `{name, length, hash}` for HMAC. */
type KeyAlgorithm = {
	name: string;
	length?: number;
	modulusLength?: number;
	publicExponent?: Uint8Array;
	hash?: { name: string };
};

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

/** The SHA digest a key algorithm names in `hash`.
 * @throws {TypeError} When `hash` is missing. */
function hashName(algorithm: unknown, dictionary: string): string {
	const hash = member(algorithm, "hash");
	if (hash === undefined) {
		throw new TypeError(`Failed to normalize algorithm: passed algorithm cannot be converted to '${dictionary}' because 'hash' is required in '${dictionary}'.`);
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

/** A dictionary member that must be an ArrayBuffer or view.
 * @throws {TypeError} When it is missing. */
function requiredBytes(algorithm: unknown, field: string, dictionary: string): Uint8Array {
	const value = member(algorithm, field);
	if (value === undefined) {
		throw new TypeError(`Failed to normalize algorithm: passed algorithm cannot be converted to '${dictionary}' because '${field}' is required in '${dictionary}'.`);
	}
	return new Uint8Array(bufferSource(value, "normalize algorithm", `'${field}'`));
}

/** A dictionary member that may be absent, as bytes. */
function optionalBytes(algorithm: unknown, field: string): Uint8Array {
	const value = member(algorithm, field);
	return value === undefined ? new Uint8Array(0) : new Uint8Array(bufferSource(value, "normalize algorithm", `'${field}'`));
}

/** A required integer dictionary member. */
function requiredNumber(algorithm: unknown, field: string, dictionary: string): number {
	const value = member(algorithm, field);
	if (value === undefined) {
		throw new TypeError(`Failed to normalize algorithm: passed algorithm cannot be converted to '${dictionary}' because '${field}' is required in '${dictionary}'.`);
	}
	return Number(value);
}

/** The bytes of a JWK field.
 * @throws {DOMException} `DataError` when it is not a string. */
function jwkBytes(value: unknown): Uint8Array {
	if (typeof value !== "string") throw domException("Invalid keyData", "DataError");
	return new Uint8Array(Buffer.from(value, "base64url"));
}

/** The base64url text of `bytes`. */
function base64url(bytes: Uint8Array): string {
	return Buffer.from(bytes).toString("base64url");
}

/** The bit length of the big-endian integer `bytes`. */
function bitLength(bytes: Uint8Array): number {
	if (bytes.length === 0) return 0;
	return (bytes.length - 1) * 8 + (32 - Math.clz32(bytes[0]));
}

/** Runs an OpenSSL operation, turning its failure into the `OperationError` Web Crypto reports.
 * @throws {DOMException} `OperationError` when `run` fails. */
function opensslOperation<T>(run: () => T): T {
	try {
		return run();
	} catch {
		throw domException("The operation failed for an operation-specific reason", "OperationError");
	}
}

/** Checks the usages requested for a key of `label`.
 * @throws {DOMException} `SyntaxError` for a usage the algorithm lacks, or none when `required`. */
function checkUsages(usages: unknown, allowed: Set<string>, label: string, required: boolean): string[] {
	const list = [...(usages as Iterable<unknown>)].map(String);
	for (const usage of list) {
		if (!allowed.has(usage)) throw domException(`Unsupported key usage for ${label} key`, "SyntaxError");
	}
	if (required && list.length === 0) throw domException("Usages cannot be empty when creating a key.", "SyntaxError");
	return [...new Set(list)];
}

/** Checks the usages requested for an RSA key of `name` and `type`, as `importKey` reports them.
 * @throws {DOMException} `SyntaxError` for a usage the algorithm or the key's half lacks,
 * `DataError` for the JWK form Node reports that way. */
function checkRsaUsages(name: string, usages: unknown, type: KeyType, jwk: boolean): string[] {
	const allowed = name === "RSA-OAEP" ? RSA_OAEP_USAGES : RSA_SIGN_USAGES;
	const list = [...(usages as Iterable<unknown>)].map(String);
	for (const usage of list) {
		if (!allowed.has(usage)) throw domException(`Unsupported key usage for a ${name} key`, "SyntaxError");
	}
	const half = type === "private"
		? (name === "RSA-OAEP" ? RSA_OAEP_PRIVATE_USAGES : RSA_SIGN_PRIVATE_USAGES)
		: (name === "RSA-OAEP" ? RSA_OAEP_PUBLIC_USAGES : RSA_SIGN_PUBLIC_USAGES);
	if (list.some((usage) => !half.has(usage))) {
		if (jwk) throw domException("Key operations and usage mismatch", "DataError");
		throw domException(`Unsupported key usage for a ${name} key`, "SyntaxError");
	}
	return [...new Set(list)];
}

/** A key, secret or not, as `SubtleCrypto` hands it out; only `SubtleCrypto` creates one. */
export class CryptoKey {
	#algorithm: KeyAlgorithm;
	#type: KeyType;
	#extractable: boolean;
	#usages: string[];
	#material: Uint8Array;

	constructor(token: symbol, algorithm: KeyAlgorithm, type: KeyType, extractable: boolean, usages: string[], material: Uint8Array) {
		if (token !== kConstruct) throw new TypeError("Illegal constructor");
		this.#algorithm = algorithm;
		this.#type = type;
		this.#extractable = extractable;
		this.#usages = usages;
		this.#material = material;
	}

	get type(): KeyType { return this.#type; }
	get extractable(): boolean { return this.#extractable; }
	get algorithm(): KeyAlgorithm { return this.#algorithm; }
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

// ---------------------------------------------------------------------------------------
// HMAC keys (Python hashlib).
// ---------------------------------------------------------------------------------------

/** An HMAC key over `material`, whose length must match an explicit `algorithm.length`. */
function hmacKey(algorithm: unknown, hash: string, material: Uint8Array, extractable: boolean, usages: string[]): CryptoKey {
	const bits = material.length * 8;
	if (bits === 0) throw domException("Zero-length key is not supported", "DataError");
	const length = member(algorithm, "length");
	if (length !== undefined && Number(length) !== bits) throw domException("Invalid key length", "DataError");
	return new CryptoKey(kConstruct, { name: "HMAC", length: bits, hash: { name: hash } }, "secret", Boolean(extractable), usages, material);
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

// ---------------------------------------------------------------------------------------
// AES keys (libcrypto).
// ---------------------------------------------------------------------------------------

/** An AES key over `material`, whose length must be 128, 192 or 256 bits. */
function aesKey(name: string, material: Uint8Array, extractable: boolean, usages: string[]): CryptoKey {
	const length = material.length * 8;
	if (!AES_LENGTHS.includes(length)) throw domException("Invalid key length", "DataError");
	return new CryptoKey(kConstruct, { name, length }, "secret", Boolean(extractable), usages, material);
}

/** The `raw`/`jwk` material of an AES key.
 * @throws {DOMException} `DataError` for another JWK key type, a mismatched `alg`, or a bad length. */
function aesMaterial(name: string, format: string, keyData: unknown, extractable: boolean): Uint8Array {
	if (format === "raw") return new Uint8Array(bufferSource(keyData, "importKey", "2nd"));
	if (format !== "jwk") throw domException(`Unable to import ${name} using ${format} format`, "NotSupportedError");
	const jwk: Dynamic = keyData;
	if (jwk === null || typeof jwk !== "object") throw new TypeError("The \"keyData\" argument must be of type object.");
	if (jwk.kty !== "oct") throw domException("Invalid JWK \"kty\" Parameter", "DataError");
	if (typeof jwk.k !== "string") throw domException("Invalid keyData", "DataError");
	if (jwk.ext === false && extractable) throw domException("JWK \"ext\" Parameter and extractable mismatch", "DataError");
	const material = new Uint8Array(Buffer.from(jwk.k, "base64url"));
	const table = AES_JWK_ALG[name];
	const alg = table === undefined ? undefined : table[material.length * 8];
	if (alg === undefined) throw domException("Invalid key length", "DataError");
	if (jwk.alg !== undefined && jwk.alg !== alg) throw domException("JWK \"alg\" does not match the requested algorithm", "DataError");
	return material;
}

/** The AES JWK of `key`. */
function aesJwk(name: string, key: CryptoKey, material: Uint8Array): Dynamic {
	const table = AES_JWK_ALG[name];
	return {
		key_ops: [...key.usages],
		ext: key.extractable,
		kty: "oct",
		k: base64url(material),
		alg: table === undefined ? undefined : table[material.length * 8],
	};
}

/** The counter block of an AES-CTR algorithm: 16 bytes, with a 1..128-bit counter length.
 * @throws {DOMException} `OperationError` for a counter of another length. */
function ctrBlock(algorithm: unknown): { counter: Uint8Array; length: number } {
	const counter = requiredBytes(algorithm, "counter", "AesCtrParams");
	if (counter.length !== 16) throw domException("algorithm.counter must contain exactly 16 bytes", "OperationError");
	const length = requiredNumber(algorithm, "length", "AesCtrParams");
	if (!Number.isInteger(length) || length < 1 || length > 128) throw domException("AES-CTR algorithm.length must be between 1 and 128", "OperationError");
	return { counter, length };
}

/** The AES-GCM tag length in bits, defaulting to 128.
 * @throws {DOMException} `OperationError` for a length Web Crypto does not allow. */
function gcmTagLength(algorithm: unknown): number {
	const requested = member(algorithm, "tagLength");
	if (requested === undefined) return 128;
	const length = Number(requested);
	if (!GCM_TAG_LENGTHS.includes(length)) throw domException(`${length} is not a valid AES-GCM tag length`, "OperationError");
	return length;
}

/** Encrypts `data` with an AES algorithm over `key`. */
function aesEncrypt(name: string, algorithm: unknown, key: Uint8Array, data: Uint8Array): Uint8Array {
	if (name === "AES-GCM") {
		const iv = requiredBytes(algorithm, "iv", "AeadParams");
		const aad = optionalBytes(algorithm, "additionalData");
		const tagLength = gcmTagLength(algorithm);
		return opensslOperation(() => openssl.aesGcmEncrypt(key, iv, data, aad, tagLength) as Uint8Array);
	}
	if (name === "AES-CBC") {
		const iv = requiredBytes(algorithm, "iv", "AesCbcParams");
		if (iv.length !== 16) throw domException("algorithm.iv must contain exactly 16 bytes", "OperationError");
		return opensslOperation(() => openssl.aesCbcEncrypt(key, iv, data) as Uint8Array);
	}
	if (name === "AES-CTR") {
		const { counter } = ctrBlock(algorithm);
		return opensslOperation(() => openssl.aesCtr(key, counter, data) as Uint8Array);
	}
	if (name === "AES-KW") {
		if (data.length === 0 || data.length % 8 !== 0 || data.length < 16) throw domException("Data must be a multiple of 8 bytes and at least 16 bytes", "OperationError");
		return opensslOperation(() => openssl.aesKwWrap(key, data) as Uint8Array);
	}
	throw domException("Unrecognized algorithm name", "NotSupportedError");
}

/** Decrypts `data` with an AES algorithm over `key`. */
function aesDecrypt(name: string, algorithm: unknown, key: Uint8Array, data: Uint8Array): Uint8Array {
	if (name === "AES-GCM") {
		const iv = requiredBytes(algorithm, "iv", "AeadParams");
		const aad = optionalBytes(algorithm, "additionalData");
		const tagLength = gcmTagLength(algorithm);
		return opensslOperation(() => openssl.aesGcmDecrypt(key, iv, data, aad, tagLength) as Uint8Array);
	}
	if (name === "AES-CBC") {
		const iv = requiredBytes(algorithm, "iv", "AesCbcParams");
		if (iv.length !== 16) throw domException("algorithm.iv must contain exactly 16 bytes", "OperationError");
		if (data.length === 0 || data.length % 16 !== 0) throw domException("The operation failed for an operation-specific reason", "OperationError");
		return opensslOperation(() => openssl.aesCbcDecrypt(key, iv, data) as Uint8Array);
	}
	if (name === "AES-CTR") {
		const { counter } = ctrBlock(algorithm);
		return opensslOperation(() => openssl.aesCtr(key, counter, data) as Uint8Array);
	}
	if (name === "AES-KW") {
		if (data.length === 0 || data.length % 8 !== 0 || data.length < 24) throw domException("Data must be a multiple of 8 bytes and at least 24 bytes", "OperationError");
		return opensslOperation(() => openssl.aesKwUnwrap(key, data) as Uint8Array);
	}
	throw domException("Unrecognized algorithm name", "NotSupportedError");
}

// ---------------------------------------------------------------------------------------
// RSA keys (libcrypto).
// ---------------------------------------------------------------------------------------

/** An RSA key over its DER, with the algorithm dictionary derived from the key.
 * @throws {DOMException} `DataError` when the DER is not a usable RSA key. */
function rsaKey(name: string, hash: string, der: Uint8Array, type: KeyType, extractable: boolean, usages: string[]): CryptoKey {
	let components: Dynamic;
	try {
		components = openssl.rsaExport(der, type === "private");
	} catch {
		throw domException("Invalid keyData", "DataError");
	}
	const algorithm: KeyAlgorithm = { name, modulusLength: bitLength(components.n as Uint8Array), publicExponent: components.e as Uint8Array, hash: { name: hash } };
	return new CryptoKey(kConstruct, algorithm, type, extractable, usages, der);
}

/** The RSA key a JWK describes, as DER.
 * @throws {DOMException} `DataError` for a malformed or inconsistent JWK. */
function rsaJwkMaterial(name: string, hash: string, jwk: Dynamic, extractable: boolean): { type: KeyType; der: Uint8Array } {
	if (jwk === null || typeof jwk !== "object") throw new TypeError("The \"keyData\" argument must be of type object.");
	if (jwk.kty !== "RSA") throw domException("Invalid JWK \"kty\" Parameter", "DataError");
	if (jwk.ext === false && extractable) throw domException("JWK \"ext\" Parameter and extractable mismatch", "DataError");
	const table = RSA_JWK_ALG[hash];
	const alg = table === undefined ? undefined : table[name];
	if (jwk.alg !== undefined && jwk.alg !== alg) throw domException("JWK \"alg\" does not match the requested algorithm", "DataError");
	const n = jwkBytes(jwk.n);
	const e = jwkBytes(jwk.e);
	const isPrivate = jwk.d !== undefined;
	const empty = new Uint8Array(0);
	const d = isPrivate ? jwkBytes(jwk.d) : empty;
	const p = isPrivate ? jwkBytes(jwk.p) : empty;
	const q = isPrivate ? jwkBytes(jwk.q) : empty;
	const dp = isPrivate ? jwkBytes(jwk.dp) : empty;
	const dq = isPrivate ? jwkBytes(jwk.dq) : empty;
	const qi = isPrivate ? jwkBytes(jwk.qi) : empty;
	let der: Uint8Array;
	try {
		der = openssl.rsaImportJwk(isPrivate, n, e, d, p, q, dp, dq, qi) as Uint8Array;
	} catch {
		throw domException("Invalid keyData", "DataError");
	}
	return { type: isPrivate ? "private" : "public", der };
}

/** The RSA JWK of `key`. */
function rsaJwkExport(name: string, key: CryptoKey, der: Uint8Array): Dynamic {
	const privateKey = key.type === "private";
	const components: Dynamic = opensslOperation(() => openssl.rsaExport(der, privateKey) as Dynamic);
	const hash = key.algorithm.hash?.name ?? "SHA-256";
	const table = RSA_JWK_ALG[hash];
	const jwk: Dynamic = {
		key_ops: [...key.usages],
		ext: key.extractable,
		kty: "RSA",
		n: base64url(components.n as Uint8Array),
		e: base64url(components.e as Uint8Array),
		alg: table === undefined ? undefined : table[name],
	};
	if (privateKey) {
		jwk.d = base64url(components.d as Uint8Array);
		jwk.p = base64url(components.p as Uint8Array);
		jwk.q = base64url(components.q as Uint8Array);
		jwk.dp = base64url(components.dp as Uint8Array);
		jwk.dq = base64url(components.dq as Uint8Array);
		jwk.qi = base64url(components.qi as Uint8Array);
	}
	return jwk;
}

/** The `hash` and `saltLength` of an RSA signing algorithm, and its libcrypto padding name. */
function rsaPadding(name: string, algorithm: unknown): { padding: string; saltLength: number } {
	if (name === "RSA-PSS") {
		const saltLength = requiredNumber(algorithm, "saltLength", "RsaPssParams");
		return { padding: "pss", saltLength };
	}
	return { padding: "pkcs1", saltLength: 0 };
}

/** Encrypts `data` with `algorithm` over `key`, checking the key may do `usage`. */
function encryptWith(name: string, algorithm: unknown, key: CryptoKey, usage: string, data: Uint8Array): Uint8Array {
	const material = CryptoKey.material(key, name, usage);
	if (name === "RSA-OAEP") {
		const hash = key.algorithm.hash?.name ?? "SHA-256";
		const label = optionalBytes(algorithm, "label");
		return opensslOperation(() => openssl.rsaEncrypt(material, hash, label, data) as Uint8Array);
	}
	return aesEncrypt(name, algorithm, material, data);
}

/** Decrypts `data` with `algorithm` over `key`, checking the key may do `usage`. */
function decryptWith(name: string, algorithm: unknown, key: CryptoKey, usage: string, data: Uint8Array): Uint8Array {
	const material = CryptoKey.material(key, name, usage);
	if (name === "RSA-OAEP") {
		const hash = key.algorithm.hash?.name ?? "SHA-256";
		const label = optionalBytes(algorithm, "label");
		return opensslOperation(() => openssl.rsaDecrypt(material, hash, label, data) as Uint8Array);
	}
	return aesDecrypt(name, algorithm, material, data);
}

// ---------------------------------------------------------------------------------------
// Key generation and import.
// ---------------------------------------------------------------------------------------

/** Generates an HMAC key. */
function generateHmac(algorithm: unknown, extractable: boolean, usages: unknown): CryptoKey {
	const hash = hashName(algorithm, "HmacKeyGenParams");
	const allowed = checkUsages(usages, HMAC_USAGES, "an HMAC", true);
	const requested = member(algorithm, "length");
	const bits = requested === undefined ? HASHES[hash].block : Number(requested);
	if (!Number.isInteger(bits) || bits <= 0) throw domException("Invalid key length", "OperationError");
	const material = new Uint8Array(randomBytes(Math.ceil(bits / 8)) as Buffer);
	return new CryptoKey(kConstruct, { name: "HMAC", length: bits, hash: { name: hash } }, "secret", Boolean(extractable), allowed, material);
}

/** Generates an AES key. */
function generateAes(name: string, algorithm: unknown, extractable: boolean, usages: unknown): CryptoKey {
	const allowed = checkUsages(usages, name === "AES-KW" ? AES_KW_USAGES : AES_USAGES, "an AES", true);
	const length = Number(member(algorithm, "length"));
	if (!AES_LENGTHS.includes(length)) throw domException("AES key length must be 128, 192, or 256 bits", "OperationError");
	const material = new Uint8Array(randomBytes(length / 8) as Buffer);
	return new CryptoKey(kConstruct, { name, length }, "secret", Boolean(extractable), allowed, material);
}

/** Generates an RSA key pair, splitting the usages between its halves. */
function generateRsa(name: string, algorithm: unknown, extractable: boolean, usages: unknown): { publicKey: CryptoKey; privateKey: CryptoKey } {
	const hash = hashName(algorithm, "RsaHashedKeyGenParams");
	const allowed = name === "RSA-OAEP" ? RSA_OAEP_USAGES : RSA_SIGN_USAGES;
	const list = [...(usages as Iterable<unknown>)].map(String);
	for (const usage of list) {
		if (!allowed.has(usage)) throw domException("Unsupported key usage for a RSA key", "SyntaxError");
	}
	const privateAllowed = name === "RSA-OAEP" ? RSA_OAEP_PRIVATE_USAGES : RSA_SIGN_PRIVATE_USAGES;
	const publicAllowed = name === "RSA-OAEP" ? RSA_OAEP_PUBLIC_USAGES : RSA_SIGN_PUBLIC_USAGES;
	if (!list.some((usage) => privateAllowed.has(usage))) throw domException("Usages cannot be empty when creating a key.", "SyntaxError");
	const modulusLength = Number(member(algorithm, "modulusLength"));
	const exponent = member(algorithm, "publicExponent");
	if (!Number.isInteger(modulusLength) || modulusLength < 1 || exponent === undefined) {
		throw new TypeError("Failed to normalize algorithm: passed algorithm cannot be converted to 'RsaHashedKeyGenParams' because 'modulusLength' and 'publicExponent' are required in 'RsaHashedKeyGenParams'.");
	}
	const publicExponent = new Uint8Array(bufferSource(exponent, "generateKey", "'publicExponent'"));
	const pair = opensslOperation(() => openssl.rsaGenerate(modulusLength, publicExponent) as Dynamic);
	const publicUsages = [...new Set(list.filter((usage) => publicAllowed.has(usage)))];
	const privateUsages = [...new Set(list.filter((usage) => privateAllowed.has(usage)))];
	const publicKey = rsaKey(name, hash, pair.publicKey as Uint8Array, "public", Boolean(extractable), publicUsages);
	const privateKey = rsaKey(name, hash, pair.privateKey as Uint8Array, "private", Boolean(extractable), privateUsages);
	return { publicKey, privateKey };
}

/** Imports an HMAC key. */
function importHmac(algorithm: unknown, format: string, keyData: unknown, extractable: boolean, usages: unknown): CryptoKey {
	const hash = hashName(algorithm, "HmacImportParams");
	const allowed = checkUsages(usages, HMAC_USAGES, "an HMAC", false);
	let material: Uint8Array;
	if (format === "raw") material = new Uint8Array(bufferSource(keyData, "importKey", "2nd"));
	else if (format === "jwk") material = jwkMaterial(keyData, hash, Boolean(extractable));
	else throw domException(`Unable to import HMAC key with format ${format}`, "NotSupportedError");
	return hmacKey(algorithm, hash, material, extractable, allowed);
}

/** Imports an AES key. */
function importAes(name: string, algorithm: unknown, format: string, keyData: unknown, extractable: boolean, usages: unknown): CryptoKey {
	const allowed = checkUsages(usages, name === "AES-KW" ? AES_KW_USAGES : AES_USAGES, "an AES", false);
	const material = aesMaterial(name, format, keyData, Boolean(extractable));
	return aesKey(name, material, extractable, allowed);
}

/** Imports an RSA key. */
function importRsa(name: string, algorithm: unknown, format: string, keyData: unknown, extractable: boolean, usages: unknown): CryptoKey {
	const hash = hashName(algorithm, "RsaHashedImportParams");
	let type: KeyType;
	let der: Uint8Array;
	if (format === "pkcs8") {
		type = "private";
		der = new Uint8Array(bufferSource(keyData, "importKey", "2nd"));
	} else if (format === "spki") {
		type = "public";
		der = new Uint8Array(bufferSource(keyData, "importKey", "2nd"));
	} else if (format === "jwk") {
		const parsed = rsaJwkMaterial(name, hash, keyData, Boolean(extractable));
		type = parsed.type;
		der = parsed.der;
	} else {
		throw domException(`Unable to import ${name} using ${format} format`, "NotSupportedError");
	}
	const checked = checkRsaUsages(name, usages, type, format === "jwk");
	return rsaKey(name, hash, der, type, Boolean(extractable), checked);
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

	async generateKey(algorithm: unknown, extractable: boolean, usages: Iterable<string>): Promise<CryptoKey | { publicKey: CryptoKey; privateKey: CryptoKey }> {
		const name = algorithmName(algorithm, KEY_ALGORITHMS);
		if (name === "HMAC") return generateHmac(algorithm, extractable, usages);
		if (AES_ALGORITHMS.includes(name)) return generateAes(name, algorithm, extractable, usages);
		return generateRsa(name, algorithm, extractable, usages);
	}

	async importKey(format: string, keyData: unknown, algorithm: unknown, extractable: boolean, usages: Iterable<string>): Promise<CryptoKey> {
		const name = algorithmName(algorithm, KEY_ALGORITHMS);
		if (name === "HMAC") return importHmac(algorithm, format, keyData, extractable, usages);
		if (AES_ALGORITHMS.includes(name)) return importAes(name, algorithm, format, keyData, extractable, usages);
		return importRsa(name, algorithm, format, keyData, extractable, usages);
	}

	async exportKey(format: string, key: CryptoKey): Promise<ArrayBuffer | JsonWebKey> {
		const material = CryptoKey.exportable(key);
		const name = key.algorithm.name;
		if (name === "HMAC") {
			if (format === "raw") return arrayBuffer(material);
			if (format === "jwk") {
				return { key_ops: [...key.usages], ext: key.extractable, kty: "oct", k: base64url(material), alg: HASHES[key.algorithm.hash?.name ?? "SHA-256"].jwk };
			}
			throw domException(`Unable to export HMAC key with format ${format}`, "NotSupportedError");
		}
		if (AES_ALGORITHMS.includes(name)) {
			if (format === "raw") return arrayBuffer(material);
			if (format === "jwk") return aesJwk(name, key, material);
			throw domException(`Unable to export ${name} key with format ${format}`, "NotSupportedError");
		}
		if (format === "pkcs8") {
			if (key.type !== "private") throw domException(`Unable to export ${name} ${key.type} key using pkcs8 format`, "NotSupportedError");
			return arrayBuffer(material);
		}
		if (format === "spki") {
			if (key.type !== "public") throw domException(`Unable to export ${name} ${key.type} key using spki format`, "NotSupportedError");
			return arrayBuffer(material);
		}
		if (format === "jwk") return rsaJwkExport(name, key, material);
		throw domException(`Unable to export ${name} key with format ${format}`, "NotSupportedError");
	}

	async sign(algorithm: unknown, key: CryptoKey, data: unknown): Promise<ArrayBuffer> {
		const name = algorithmName(algorithm, SIGN_ALGORITHMS);
		const bytes = bufferSource(data, "sign", "3rd");
		if (name === "HMAC") {
			const material = CryptoKey.material(key, name, "sign");
			return arrayBuffer(hmacDigest(material, HASHES[key.algorithm.hash?.name ?? "SHA-256"].python, bytes));
		}
		const der = CryptoKey.material(key, name, "sign");
		const hash = key.algorithm.hash?.name ?? "SHA-256";
		const { padding, saltLength } = rsaPadding(name, algorithm);
		return arrayBuffer(opensslOperation(() => openssl.rsaSign(der, hash, padding, saltLength, bytes) as Uint8Array));
	}

	async verify(algorithm: unknown, key: CryptoKey, signature: unknown, data: unknown): Promise<boolean> {
		const name = algorithmName(algorithm, SIGN_ALGORITHMS);
		const expected = bufferSource(signature, "verify", "3rd");
		const bytes = bufferSource(data, "verify", "4th");
		if (name === "HMAC") {
			const material = CryptoKey.material(key, name, "verify");
			const actual = hmacDigest(material, HASHES[key.algorithm.hash?.name ?? "SHA-256"].python, bytes);
			return actual.length === expected.length && hashlibNative.compare_digest(actual, expected);
		}
		const der = CryptoKey.material(key, name, "verify");
		const hash = key.algorithm.hash?.name ?? "SHA-256";
		const { padding, saltLength } = rsaPadding(name, algorithm);
		return opensslOperation(() => openssl.rsaVerify(der, hash, padding, saltLength, expected, bytes) as boolean);
	}

	async encrypt(algorithm: unknown, key: CryptoKey, data: unknown): Promise<ArrayBuffer> {
		const name = algorithmName(algorithm, ENCRYPT_ALGORITHMS);
		const bytes = bufferSource(data, "encrypt", "3rd");
		return arrayBuffer(encryptWith(name, algorithm, key, "encrypt", bytes));
	}

	async decrypt(algorithm: unknown, key: CryptoKey, data: unknown): Promise<ArrayBuffer> {
		const name = algorithmName(algorithm, ENCRYPT_ALGORITHMS);
		const bytes = bufferSource(data, "decrypt", "3rd");
		return arrayBuffer(decryptWith(name, algorithm, key, "decrypt", bytes));
	}

	async wrapKey(format: string, key: CryptoKey, wrappingKey: CryptoKey, algorithm: unknown): Promise<ArrayBuffer> {
		const name = algorithmName(algorithm, WRAP_ALGORITHMS);
		const exported = await this.exportKey(format, key);
		const bytes = exported instanceof ArrayBuffer ? new Uint8Array(exported) : new TextEncoder().encode(JSON.stringify(exported));
		return arrayBuffer(encryptWith(name, algorithm, wrappingKey, "wrapKey", bytes));
	}

	async unwrapKey(format: string, wrappedKey: unknown, unwrappingKey: CryptoKey, unwrapAlgorithm: unknown, unwrappedKeyAlgorithm: unknown, extractable: boolean, keyUsages: Iterable<string>): Promise<CryptoKey> {
		const name = algorithmName(unwrapAlgorithm, WRAP_ALGORITHMS);
		const wrapped = bufferSource(wrappedKey, "unwrapKey", "2nd");
		const bytes = decryptWith(name, unwrapAlgorithm, unwrappingKey, "unwrapKey", wrapped);
		if (format === "jwk") return this.importKey(format, JSON.parse(new TextDecoder().decode(bytes)), unwrappedKeyAlgorithm, extractable, keyUsages);
		return this.importKey(format, bytes, unwrappedKeyAlgorithm, extractable, keyUsages);
	}

	async deriveBits(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
	async deriveKey(algorithm: unknown): Promise<never> { throw unsupported(algorithm); }
}

/** `crypto.subtle`. */
export const subtle = new SubtleCrypto(kConstruct);
