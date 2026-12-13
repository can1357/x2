// node:crypto — hashing, HMAC, key derivation (PBKDF2, scrypt, HKDF), randomness and
// the Web Crypto `crypto` object, over Python's `_hashlib` and `posix.urandom`.
// X509 certificates and their asymmetric keys use the native OpenSSL certificate API, and
// the symmetric ciphers (`createCipheriv`, `getCiphers`, `getCipherInfo`) libcrypto's EVP
// ciphers (internal:crypto/cipher). Signatures, Diffie-Hellman and secret KeyObjects are
// not provided.
//
// Ported from Node.js lib/crypto.js, lib/internal/crypto/pbkdf2.js, scrypt.js and
// hkdf.js; the parameter checks Node delegates to OpenSSL (scrypt memory limits,
// HKDF output bound) follow OpenSSL 3's providers/implementations/kdfs/scrypt.c
// and RFC 5869.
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
import * as cryptoNative from "internal:crypto/native";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, outOfRange } from "internal:errors";
import { nextTick } from "internal:loop";
import { callKw } from "internal:pyutil";
import { validateFunction, validateInt32, validateInteger, validateString, validateUint32 } from "internal:validators";
import { crypto as webcrypto } from "internal:webcrypto";
import { subtle } from "internal:crypto/subtle";
import { Hash, Hmac, createHash, createHmac, digestSize, getHashes, hash, hmacDigest, newPythonHash } from "internal:crypto/hash";
import { randomBytes, randomFill, randomFillSync, randomInt, randomUUID } from "internal:crypto/random";
import { KeyObject, X509Certificate, createPrivateKey, createPublicKey } from "internal:crypto/x509";
import { Cipheriv, Decipheriv, createCipheriv, createDecipheriv, getCipherInfo, getCiphers } from "internal:crypto/cipher";
import {
	bytesOf,
	getArrayBufferOrView,
	isAnyArrayBuffer,
	isArrayBufferView,
	isXof,
	resolveDigest,
	toBuf,
	validateByteSource,
} from "internal:crypto/util";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type Callback = (this: unknown, ...args: unknown[]) => void;

/** Node's buffer.kMaxLength. */
const kMaxLength = 2 ** 53 - 1;

/** The Python digest behind a Node digest name, or `undefined` when unknown to Node or absent from this build. */
function availableDigest(name: string): string | undefined {
	const pythonName = resolveDigest(name);
	if (pythonName === undefined || pythonName === "legacy") return pythonName;
	return newPythonHash(pythonName) === undefined ? undefined : pythonName;
}

function invalidDigest(name: string): Error {
	return codedError("ERR_CRYPTO_INVALID_DIGEST", `Invalid digest: ${name}`, TypeError);
}

// --- PBKDF2 -----------------------------------------------------------------

interface Pbkdf2Job {
	password: Uint8Array;
	salt: Uint8Array;
	iterations: number;
	keylen: number;
	digest: string;
}

function pbkdf2Check(password: unknown, salt: unknown, iterations: unknown, keylen: unknown, digest: unknown): Pbkdf2Job {
	validateString(digest, "digest");
	const passwordBytes = getArrayBufferOrView(password, "password");
	const saltBytes = getArrayBufferOrView(salt, "salt");
	// OpenSSL takes these as signed ints.
	validateInt32(iterations, "iterations", 1);
	validateInt32(keylen, "keylen", 0);
	const pythonName = availableDigest(digest);
	if (pythonName === undefined) throw invalidDigest(digest);
	return { password: passwordBytes, salt: saltBytes, iterations: iterations as number, keylen: keylen as number, digest: pythonName };
}

/** Runs a checked PBKDF2 job: the derived key, or the error Node reports for it. */
function pbkdf2Run(job: Pbkdf2Job): Buffer | Error {
	if (job.keylen === 0 || job.digest === "legacy" || isXof(job.digest)) return new Error("PBKDF2 derivation failed");
	return Buffer.from(hashlibNative.pbkdf2_hmac(job.digest, job.password, job.salt, job.iterations, job.keylen));
}

export function pbkdf2Sync(password: unknown, salt: unknown, iterations: unknown, keylen: unknown, digest: unknown): Buffer {
	const result = pbkdf2Run(pbkdf2Check(password, salt, iterations, keylen, digest));
	if (result instanceof Error) throw result;
	return result;
}

export function pbkdf2(password: unknown, salt: unknown, iterations: unknown, keylen: unknown, digest: unknown, callback?: unknown): void {
	if (typeof digest === "function") {
		callback = digest;
		digest = undefined;
	}
	const job = pbkdf2Check(password, salt, iterations, keylen, digest);
	validateFunction(callback, "callback");
	const result = pbkdf2Run(job);
	if (result instanceof Error) nextTick(callback as Callback, result);
	else nextTick(callback as Callback, null, result);
}

// --- scrypt -----------------------------------------------------------------

const scryptDefaults = { N: 16384, r: 8, p: 1, maxmem: 32 << 20 };

interface ScryptJob {
	password: Uint8Array;
	salt: Uint8Array;
	keylen: number;
	N: number;
	r: number;
	p: number;
	maxmem: number;
}

function incompatibleOptionPair(a: string, b: string): Error {
	return codedError("ERR_INCOMPATIBLE_OPTION_PAIR", `Option "${a}" cannot be used in combination with option "${b}"`, TypeError);
}

function scryptCheck(password: unknown, salt: unknown, keylen: unknown, options: Dynamic): ScryptJob {
	const passwordBytes = getArrayBufferOrView(password, "password");
	const saltBytes = getArrayBufferOrView(salt, "salt");
	validateInt32(keylen, "keylen", 0);
	let { N, r, p, maxmem } = scryptDefaults;
	if (options && options !== scryptDefaults) {
		const hasN = options.N !== undefined;
		if (hasN) {
			N = options.N;
			validateUint32(N, "N");
		}
		if (options.cost !== undefined) {
			if (hasN) throw incompatibleOptionPair("N", "cost");
			N = options.cost;
			validateUint32(N, "cost");
		}
		const hasR = options.r !== undefined;
		if (hasR) {
			r = options.r;
			validateUint32(r, "r");
		}
		if (options.blockSize !== undefined) {
			if (hasR) throw incompatibleOptionPair("r", "blockSize");
			r = options.blockSize;
			validateUint32(r, "blockSize");
		}
		const hasP = options.p !== undefined;
		if (hasP) {
			p = options.p;
			validateUint32(p, "p");
		}
		if (options.parallelization !== undefined) {
			if (hasP) throw incompatibleOptionPair("p", "parallelization");
			p = options.parallelization;
			validateUint32(p, "parallelization");
		}
		if (options.maxmem !== undefined) {
			maxmem = options.maxmem;
			validateInteger(maxmem, "maxmem", 0);
		}
		if (N === 0) N = scryptDefaults.N;
		if (r === 0) r = scryptDefaults.r;
		if (p === 0) p = scryptDefaults.p;
		if (maxmem === 0) maxmem = scryptDefaults.maxmem;
	}
	const paramsError = scryptParamsError(N, r, p, maxmem);
	if (paramsError !== undefined) throw paramsError;
	return { password: passwordBytes, salt: saltBytes, keylen: keylen as number, N, r, p, maxmem };
}

/**
 * OpenSSL's scrypt parameter checks (scrypt_alg in providers/implementations/kdfs/scrypt.c),
 * in 64-bit arithmetic: N must be a power of two above 1, and the B and V buffers
 * (128·r·p and 128·r·(N+2) bytes) must fit the limits and `maxmem`.
 */
function scryptParamsError(N: number, r: number, p: number, maxmem: number): Error | undefined {
	const n = BigInt(N);
	const rr = BigInt(r);
	const pp = BigInt(p);
	if (n < 2n || (n & (n - 1n)) !== 0n) return codedError("ERR_CRYPTO_INVALID_SCRYPT_PARAMS", "Invalid scrypt params", RangeError);
	const memoryLimit = codedError(
		"ERR_CRYPTO_INVALID_SCRYPT_PARAMS",
		"Invalid scrypt params: error:030000AC:digital envelope routines::memory limit exceeded",
		RangeError,
	);
	const uint64Max = (1n << 64n) - 1n;
	if (pp > ((1n << 30n) - 1n) / rr) return memoryLimit;
	if (16n * rr <= 63n && n >= 1n << (16n * rr)) return memoryLimit;
	const bLen = pp * 128n * rr;
	if (bLen > 2147483647n) return memoryLimit;
	if (n + 2n > uint64Max / 128n / rr) return memoryLimit;
	const vLen = 128n * rr * (n + 2n);
	if (bLen > uint64Max - vLen || bLen + vLen > BigInt(maxmem)) return memoryLimit;
	return undefined;
}

function scryptRun(job: ScryptJob): Buffer {
	if (job.keylen === 0) return Buffer.alloc(0);
	// Python caps maxmem at INT_MAX; the limit check above already applied Node's maxmem.
	const raw = callKw(hashlibNative.scrypt, [job.password], {
		salt: job.salt,
		n: job.N,
		r: job.r,
		p: job.p,
		maxmem: Math.min(job.maxmem, 2147483647),
		dklen: job.keylen,
	});
	return Buffer.from(raw);
}

export function scryptSync(password: unknown, salt: unknown, keylen: unknown, options: unknown = scryptDefaults): Buffer {
	return scryptRun(scryptCheck(password, salt, keylen, options));
}

export function scrypt(password: unknown, salt: unknown, keylen: unknown, options: unknown, callback: unknown = scryptDefaults): void {
	if (callback === scryptDefaults) {
		callback = options;
		options = scryptDefaults;
	}
	const job = scryptCheck(password, salt, keylen, options);
	validateFunction(callback, "callback");
	nextTick(callback as Callback, null, scryptRun(job));
}

// --- HKDF (RFC 5869) --------------------------------------------------------

interface HkdfJob {
	digest: string;
	key: Uint8Array;
	salt: Uint8Array;
	info: Uint8Array;
	length: number;
}

function hkdfCheck(digest: unknown, key: unknown, salt: unknown, info: unknown, length: unknown): HkdfJob {
	validateString(digest, "digest");
	const ikm = toBuf(key);
	if (!isAnyArrayBuffer(ikm) && !isArrayBufferView(ikm)) {
		throw invalidArgType("ikm", ["string", "SecretKeyObject", "ArrayBuffer", "TypedArray", "DataView", "Buffer"], ikm);
	}
	const saltBytes = validateByteSource(salt, "salt");
	const infoBytes = validateByteSource(info, "info");
	validateInteger(length, "length", 0, kMaxLength);
	if (infoBytes.length > 1024) throw outOfRange("info", "must not contain more than 1024 bytes", infoBytes.length);

	const pythonName = availableDigest(digest);
	if (pythonName === undefined) throw invalidDigest(digest);
	if (pythonName !== "legacy") {
		// OpenSSL bounds the output by the digest's (default) size, XOFs included.
		const hashLength = isXof(pythonName) ? (pythonName === "shake_128" ? 16 : 32) : digestSize(pythonName);
		if ((length as number) > 255 * hashLength) throw codedError("ERR_CRYPTO_INVALID_KEYLEN", "Invalid key length", RangeError);
	}
	return { digest: pythonName, key: bytesOf(ikm), salt: saltBytes, info: infoBytes, length: length as number };
}

/** Extract-then-expand; `length` was bounded by 255 hash lengths in hkdfCheck. */
function hkdfRun(job: HkdfJob): ArrayBuffer | Error {
	if (job.length === 0 || job.digest === "legacy" || isXof(job.digest)) return new Error("HKDF derivation failed");
	const prk = hmacDigest(job.salt, job.digest, job.key);
	const okm = new Uint8Array(job.length);
	let block: Uint8Array = new Uint8Array(0);
	for (let offset = 0, counter = 1; offset < job.length; counter++) {
		block = hmacDigest(prk, job.digest, block, job.info, Uint8Array.of(counter));
		okm.set(block.subarray(0, job.length - offset), offset);
		offset += block.length;
	}
	return okm.buffer;
}

export function hkdfSync(digest: unknown, key: unknown, salt: unknown, info: unknown, length: unknown): ArrayBuffer {
	const result = hkdfRun(hkdfCheck(digest, key, salt, info, length));
	if (result instanceof Error) throw result;
	return result;
}

export function hkdf(digest: unknown, key: unknown, salt: unknown, info: unknown, length: unknown, callback: unknown): void {
	const job = hkdfCheck(digest, key, salt, info, length);
	validateFunction(callback, "callback");
	const result = hkdfRun(job);
	if (result instanceof Error) nextTick(callback as Callback, result);
	else nextTick(callback as Callback, null, result);
}

// --- Other ------------------------------------------------------------------

/** Constant-time comparison of two equally long byte sources. */
export function timingSafeEqual(buf1: unknown, buf2: unknown): boolean {
	const equal = cryptoNative.timingSafeEqual(buf1, buf2);
	if (equal !== undefined) return equal;
	for (const [name, value] of [
		["buf1", buf1],
		["buf2", buf2],
	] as const) {
		if (!isAnyArrayBuffer(value) && !isArrayBufferView(value)) {
			const message = `The "${name}" argument must be an instance of ArrayBuffer, Buffer, TypedArray, or DataView.`;
			throw codedError("ERR_INVALID_ARG_TYPE", message, TypeError);
		}
	}
	const a = bytesOf(buf1 as ArrayBufferView);
	const b = bytesOf(buf2 as ArrayBufferView);
	if (a.length !== b.length) {
		throw codedError("ERR_CRYPTO_TIMING_SAFE_EQUAL_LENGTH", "Input buffers must have the same byte length", RangeError);
	}
	return hashlibNative.compare_digest(a, b);
}

export function getFips(): number {
	return hashlibNative.get_fips_mode();
}

export function getRandomValues<T>(array: T): T {
	return webcrypto.getRandomValues(array);
}

/** Node's `crypto.constants` (OpenSSL 3 option bits and Node's TLS defaults). */
export const constants = {
	OPENSSL_VERSION_NUMBER: 810549344,
	SSL_OP_ALL: 2147485776,
	SSL_OP_ALLOW_NO_DHE_KEX: 1024,
	SSL_OP_ALLOW_UNSAFE_LEGACY_RENEGOTIATION: 262144,
	SSL_OP_CIPHER_SERVER_PREFERENCE: 4194304,
	SSL_OP_CISCO_ANYCONNECT: 32768,
	SSL_OP_COOKIE_EXCHANGE: 8192,
	SSL_OP_CRYPTOPRO_TLSEXT_BUG: 2147483648,
	SSL_OP_DONT_INSERT_EMPTY_FRAGMENTS: 2048,
	SSL_OP_LEGACY_SERVER_CONNECT: 4,
	SSL_OP_NO_COMPRESSION: 131072,
	SSL_OP_NO_ENCRYPT_THEN_MAC: 524288,
	SSL_OP_NO_QUERY_MTU: 4096,
	SSL_OP_NO_RENEGOTIATION: 1073741824,
	SSL_OP_NO_SESSION_RESUMPTION_ON_RENEGOTIATION: 65536,
	SSL_OP_NO_SSLv2: 0,
	SSL_OP_NO_SSLv3: 33554432,
	SSL_OP_NO_TICKET: 16384,
	SSL_OP_NO_TLSv1: 67108864,
	SSL_OP_NO_TLSv1_1: 268435456,
	SSL_OP_NO_TLSv1_2: 134217728,
	SSL_OP_NO_TLSv1_3: 536870912,
	SSL_OP_PRIORITIZE_CHACHA: 2097152,
	SSL_OP_TLS_ROLLBACK_BUG: 8388608,
	ENGINE_METHOD_RSA: 1,
	ENGINE_METHOD_DSA: 2,
	ENGINE_METHOD_DH: 4,
	ENGINE_METHOD_RAND: 8,
	ENGINE_METHOD_EC: 2048,
	ENGINE_METHOD_CIPHERS: 64,
	ENGINE_METHOD_DIGESTS: 128,
	ENGINE_METHOD_PKEY_METHS: 512,
	ENGINE_METHOD_PKEY_ASN1_METHS: 1024,
	ENGINE_METHOD_ALL: 65535,
	ENGINE_METHOD_NONE: 0,
	DH_CHECK_P_NOT_SAFE_PRIME: 2,
	DH_CHECK_P_NOT_PRIME: 1,
	DH_UNABLE_TO_CHECK_GENERATOR: 4,
	DH_NOT_SUITABLE_GENERATOR: 8,
	RSA_PKCS1_PADDING: 1,
	RSA_NO_PADDING: 3,
	RSA_PKCS1_OAEP_PADDING: 4,
	RSA_X931_PADDING: 5,
	RSA_PKCS1_PSS_PADDING: 6,
	RSA_PSS_SALTLEN_DIGEST: -1,
	RSA_PSS_SALTLEN_MAX_SIGN: -2,
	RSA_PSS_SALTLEN_AUTO: -2,
	defaultCoreCipherList: "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA",
	TLS1_VERSION: 769,
	TLS1_1_VERSION: 770,
	TLS1_2_VERSION: 771,
	TLS1_3_VERSION: 772,
	POINT_CONVERSION_COMPRESSED: 2,
	POINT_CONVERSION_UNCOMPRESSED: 4,
	POINT_CONVERSION_HYBRID: 6,
	defaultCipherList: "TLS_AES_256_GCM_SHA384:TLS_CHACHA20_POLY1305_SHA256:TLS_AES_128_GCM_SHA256:ECDHE-RSA-AES128-GCM-SHA256:ECDHE-ECDSA-AES128-GCM-SHA256:ECDHE-RSA-AES256-GCM-SHA384:ECDHE-ECDSA-AES256-GCM-SHA384:DHE-RSA-AES128-GCM-SHA256:ECDHE-RSA-AES128-SHA256:DHE-RSA-AES128-SHA256:ECDHE-RSA-AES256-SHA384:DHE-RSA-AES256-SHA384:ECDHE-RSA-AES256-SHA256:DHE-RSA-AES256-SHA256:HIGH:!aNULL:!eNULL:!EXPORT:!DES:!RC4:!MD5:!PSK:!SRP:!CAMELLIA",
};

export {
	Cipheriv,
	Decipheriv,
	createCipheriv,
	createDecipheriv,
	getCipherInfo,
	getCiphers,
	Hash,
	Hmac,
	KeyObject,
	X509Certificate,
	createPrivateKey,
	createPublicKey,
	createHash,
	createHmac,
	hash,
	getHashes,
	randomBytes,
	randomFill,
	randomFillSync,
	randomInt,
	randomUUID,
	subtle,
	webcrypto,
};

export default {
	Cipheriv,
	Decipheriv,
	createCipheriv,
	createDecipheriv,
	getCipherInfo,
	getCiphers,
	Hash,
	Hmac,
	KeyObject,
	X509Certificate,
	createPrivateKey,
	createPublicKey,
	createHash,
	createHmac,
	hash,
	getHashes,
	pbkdf2,
	pbkdf2Sync,
	scrypt,
	scryptSync,
	hkdf,
	hkdfSync,
	randomBytes,
	randomFill,
	randomFillSync,
	randomInt,
	randomUUID,
	getRandomValues,
	timingSafeEqual,
	getFips,
	constants,
	subtle,
	webcrypto,
};
