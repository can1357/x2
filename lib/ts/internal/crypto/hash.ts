// internal:crypto/hash — node:crypto's Hash and Hmac objects, the one-shot `hash()`
// and `getHashes()`, over Python's `_hashlib` (falling back to `hashlib` / `hmac` for
// digests only the Python builtin modules provide).
//
// Ported from Node.js lib/internal/crypto/hash.js; the C++ behaviours it relies on
// (digest encodings, XOF length checks, error texts) follow src/crypto/crypto_hash.cc
// and crypto_hmac.cc. Hash and Hmac are not stream.Transform objects here.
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
import * as builtins from "py:builtins";
import { Buffer } from "node:buffer";
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";
import { lazyModule } from "internal:pyutil";
import { validateObject, validateString, validateUint32 } from "internal:validators";
import {
	bytesOf,
	encodeDigest,
	getStringOption,
	isArrayBufferView,
	isXof,
	nodeHashNames,
	normalizeEncoding,
	opensslUnsupported,
	prepareSecretKey,
	resolveDigest,
} from "internal:crypto/util";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const hashlib: () => Dynamic = lazyModule("hashlib");
const hmacModule: () => Dynamic = lazyModule("hmac");

/** A fresh Python hash object for a Python digest name, or `undefined` if this build has none. */
export function newPythonHash(pythonName: string): Dynamic {
	try {
		return hashlibNative.new(pythonName);
	} catch (e) {
		if (!(e instanceof hashlibNative.UnsupportedDigestmodError)) throw e;
	}
	try {
		return hashlib().new(pythonName);
	} catch (e) {
		if (!(e instanceof builtins.ValueError)) throw e;
		return undefined;
	}
}

/** A Python HMAC object keyed with `key`, or `undefined` if this build lacks the digest. */
function newPythonHmac(key: Uint8Array, pythonName: string): Dynamic {
	try {
		return hashlibNative.hmac_new(key, null, pythonName);
	} catch (e) {
		if (!(e instanceof hashlibNative.UnsupportedDigestmodError)) throw e;
	}
	try {
		return hmacModule().new(key, null, pythonName);
	} catch (e) {
		if (!(e instanceof builtins.ValueError)) throw e;
		return undefined;
	}
}

/** The HMAC of the concatenated `chunks` under `key`; the digest must exist (callers resolved it). */
export function hmacDigest(key: Uint8Array, pythonName: string, ...chunks: Uint8Array[]): Buffer {
	const mac = newPythonHmac(key, pythonName);
	for (const chunk of chunks) mac.update(chunk);
	return Buffer.from(mac.digest());
}

/** The digest length in bytes of a Python digest name that is known to exist. */
export function digestSize(pythonName: string): number {
	return newPythonHash(pythonName).digest_size;
}

/** The output length OpenSSL gives an XOF when none is requested. */
function defaultXofLength(pythonName: string): number {
	return pythonName === "shake_128" ? 16 : 32;
}

function hashFinalized(): Error {
	return codedError("ERR_CRYPTO_HASH_FINALIZED", "Digest already called");
}

function notXofOrInvalidLength(): Error {
	const err: Dynamic = new Error("error:030000B2:digital envelope routines::not XOF or invalid length");
	err.library = "digital envelope routines";
	err.reason = "not XOF or invalid length";
	err.code = "ERR_OSSL_EVP_NOT_XOF_OR_INVALID_LENGTH";
	return err;
}

/** `validateEncoding`: hex input must have an even length. */
function validateEncoding(data: string, encoding: unknown): void {
	if (normalizeEncoding(encoding) === "hex" && data.length % 2 !== 0) {
		throw invalidArgValue("encoding", encoding, `is invalid for data of length ${data.length}`);
	}
}

/** Feeds `update(data, encoding)` input to a Python hash or HMAC object. */
function updateHandle(handle: Dynamic, data: unknown, encoding: unknown): void {
	if (typeof data === "string") {
		validateEncoding(data, encoding);
		handle.update(Buffer.from(data, normalizeEncoding(encoding) ?? "utf8"));
	} else if (isArrayBufferView(data)) {
		handle.update(bytesOf(data));
	} else {
		throw invalidArgType("data", ["string", "Buffer", "TypedArray", "DataView"], data);
	}
}

/** The live Python hash state a `Hash.copy()` starts from. */
class HashState {
	constructor(
		readonly handle: Dynamic,
		readonly pythonName: string,
	) {}
}

export class Hash {
	#handle: Dynamic;
	#pythonName: string;
	#outputLength: number | undefined;
	#finalized = false;

	constructor(algorithm: unknown, options?: Dynamic) {
		const copyOf = algorithm instanceof HashState ? algorithm : undefined;
		if (copyOf === undefined) validateString(algorithm, "algorithm");
		const xofLen = typeof options === "object" && options !== null ? options.outputLength : undefined;
		if (xofLen !== undefined) validateUint32(xofLen, "options.outputLength");
		if (copyOf !== undefined) {
			this.#handle = copyOf.handle.copy();
			this.#pythonName = copyOf.pythonName;
		} else {
			const pythonName = resolveDigest(algorithm as string);
			if (pythonName === "legacy") throw opensslUnsupported();
			const handle = pythonName === undefined ? undefined : newPythonHash(pythonName);
			if (handle === undefined) throw new Error("Digest method not supported");
			this.#handle = handle;
			this.#pythonName = pythonName as string;
		}
		if (isXof(this.#pythonName)) {
			this.#outputLength = xofLen ?? defaultXofLength(this.#pythonName);
		} else if (xofLen !== undefined && xofLen !== this.#handle.digest_size) {
			throw notXofOrInvalidLength();
		}
	}

	copy(options?: Dynamic): Hash {
		if (this.#finalized) throw hashFinalized();
		return new Hash(new HashState(this.#handle, this.#pythonName), options);
	}

	update(data: unknown, encoding?: unknown): this {
		if (this.#finalized) throw hashFinalized();
		updateHandle(this.#handle, data, encoding);
		return this;
	}

	digest(outputEncoding?: unknown): Buffer | string {
		if (this.#finalized) throw hashFinalized();
		const raw = this.#outputLength === undefined ? this.#handle.digest() : this.#handle.digest(this.#outputLength);
		this.#finalized = true;
		return encodeDigest(Buffer.from(raw), outputEncoding && `${outputEncoding}`);
	}
}

export class Hmac {
	#handle: Dynamic;
	#finalized = false;

	constructor(hmac: unknown, key: unknown, options?: unknown) {
		validateString(hmac, "hmac");
		const encoding = getStringOption(options, "encoding");
		const keyBytes = prepareSecretKey(key, encoding);
		const pythonName = resolveDigest(hmac);
		if (pythonName === "legacy") throw opensslUnsupported();
		// OpenSSL's HMAC rejects XOFs without queuing an error, which Node reports as the empty error.
		if (pythonName !== undefined && isXof(pythonName)) throw new Error("error:00000000:lib(0)::reason(0)");
		const handle = pythonName === undefined ? undefined : newPythonHmac(keyBytes, pythonName);
		if (handle === undefined) throw codedError("ERR_CRYPTO_INVALID_DIGEST", `Invalid digest: ${hmac}`, TypeError);
		this.#handle = handle;
	}

	update(data: unknown, encoding?: unknown): this {
		if (this.#finalized) throw hashFinalized();
		updateHandle(this.#handle, data, encoding);
		return this;
	}

	/** After the first call Node returns an empty digest instead of throwing. */
	digest(outputEncoding?: unknown): Buffer | string {
		if (this.#finalized) {
			const empty = Buffer.alloc(0);
			if (outputEncoding && outputEncoding !== "buffer") return empty.toString(outputEncoding as string);
			return empty;
		}
		const raw = this.#handle.digest();
		this.#finalized = true;
		return encodeDigest(Buffer.from(raw), outputEncoding && `${outputEncoding}`);
	}
}

export function createHash(algorithm: unknown, options?: unknown): Hash {
	return new Hash(algorithm, options);
}

export function createHmac(hmac: unknown, key: unknown, options?: unknown): Hmac {
	return new Hmac(hmac, key, options);
}

/** One-shot digest: `hash(algorithm, input, outputEncoding = 'hex')` or `hash(algorithm, input, { outputEncoding, outputLength })`. */
export function hash(algorithm: unknown, input: unknown, options?: Dynamic): Buffer | string {
	validateString(algorithm, "algorithm");
	if (typeof input !== "string" && !isArrayBufferView(input)) {
		throw invalidArgType("input", ["Buffer", "TypedArray", "DataView", "string"], input);
	}
	let outputEncoding: Dynamic;
	let outputLength: Dynamic;
	if (typeof options === "string") {
		outputEncoding = options;
	} else if (options !== undefined) {
		validateObject(options, "options");
		outputLength = options.outputLength;
		outputEncoding = options.outputEncoding;
	}
	outputEncoding ??= "hex";
	let normalized: string | undefined = outputEncoding;
	if (normalized !== "hex") {
		validateString(outputEncoding, "outputEncoding");
		normalized = normalizeEncoding(outputEncoding);
		if (normalized === undefined) {
			if (outputEncoding.toLowerCase() === "buffer") normalized = "buffer";
			else throw invalidArgValue("outputEncoding", outputEncoding);
		}
	}
	if (outputLength !== undefined) validateUint32(outputLength, "outputLength");

	const pythonName = resolveDigest(algorithm);
	if (pythonName === "legacy") throw opensslUnsupported();
	const handle = pythonName === undefined ? undefined : newPythonHash(pythonName);
	if (handle === undefined) throw new Error(`Digest method ${algorithm} is not supported`);
	handle.update(typeof input === "string" ? Buffer.from(input) : bytesOf(input as ArrayBufferView));
	let raw: Dynamic;
	if (isXof(pythonName as string)) {
		raw = handle.digest(outputLength ?? defaultXofLength(pythonName as string));
	} else {
		if (outputLength !== undefined && outputLength !== handle.digest_size) {
			throw new Error(`Output length ${outputLength} is invalid for ${algorithm}, which does not support XOF`);
		}
		raw = handle.digest();
	}
	const bytes = Buffer.from(raw);
	return normalized === "buffer" ? bytes : bytes.toString(normalized);
}

/** Node's digest names whose Python digest this build provides, sorted like Node's list. */
export function getHashes(): string[] {
	const available = builtins.list(hashlib().algorithms_available) as string[];
	return nodeHashNames.filter((name) => available.includes(resolveDigest(name) as string));
}

export default { Hash, Hmac, createHash, createHmac, hash, getHashes, newPythonHash, hmacDigest, digestSize };
