import * as hashlib from "py:_hashlib";
import type * as Builtins from "py:builtins";
import { codedError } from "internal:errors";
import { hashResult, inputBytes } from "internal:bun/sha256";

// Only advertise algorithms for which the native digest engine has an implementation.
const algorithms = [
	"blake2b512", "blake2s256", "md5", "ripemd160", "sha1", "sha224", "sha256", "sha384", "sha512",
	"sha512-224", "sha512-256", "sha3-224", "sha3-256", "sha3-384", "sha3-512", "shake128", "shake256",
];

function algorithmName(value: unknown): string {
	if (typeof value !== "string") throw codedError("ERR_INVALID_ARG_TYPE", "algorithm must be a string", TypeError);
	const name = value.toLowerCase();
	switch (name) {
		case "sha-1": case "sha-224": case "sha-256": case "sha-384": case "sha-512": return `sha${name.slice(4)}`;
		case "sha-512/224": return "sha512-224";
		case "sha-512/256": return "sha512-256";
		case "shake-128": return "shake128";
		case "shake-256": return "shake256";
		case "rmd160": return "ripemd160";
	}
	if (!algorithms.includes(name)) throw codedError("ERR_INVALID_ARG_TYPE", `Unsupported algorithm ${value}`, TypeError);
	return name;
}

const copyToken = Symbol();
interface State {
	readonly digest_size: number;
	copy(): State;
	update(bytes: Uint8Array): void;
	digest(length?: number): Builtins.bytes;
}

function digestSize(state: State, name: string): number {
	return name === "shake128" ? 16 : name === "shake256" ? 32 : state.digest_size;
}

function finish(state: State, name: string) {
	if (name === "shake128") return state.digest(16);
	if (name === "shake256") return state.digest(32);
	return state.digest();
}

export class CryptoHasher {
	#name: string;
	#keyed: boolean;
	#state: State | null;

	constructor(algorithm: unknown, key?: unknown) {
		if (key === copyToken && algorithm instanceof CryptoHasher) {
			this.#state = algorithm.#live().copy();
			this.#name = algorithm.#name;
			this.#keyed = algorithm.#keyed;
			return;
		}
		this.#name = algorithmName(algorithm);
		this.#keyed = key != null;
		if (this.#keyed) {
			if (this.#name === "shake128" || this.#name === "shake256" || this.#name === "blake2s256") {
				throw new Error("HMAC is not supported for this algorithm yet");
			}
			this.#state = hashlib.hmac_new(inputBytes(key, undefined, true), null, this.#name);
		} else {
			this.#state = hashlib.new(this.#name);
		}
	}

	#live(): State {
		if (this.#state === null) throw new Error("HMAC has been consumed and is no longer usable");
		return this.#state;
	}

	static get algorithms(): string[] { return algorithms.slice(); }
	static hash(algorithm: unknown, input: unknown, output?: unknown) {
		const name = algorithmName(algorithm);
		const state = hashlib.new(name, inputBytes(input));
		const digest = finish(state, name);
		return hashResult(digest, output, digestSize(state, name), true);
	}

	get algorithm(): string { this.#live(); return this.#name; }
	get byteLength(): number {
		return digestSize(this.#live(), this.#name);
	}
	copy(): CryptoHasher { return new CryptoHasher(this, copyToken); }
	update(input: unknown, encoding?: unknown): this {
		this.#live().update(inputBytes(input, encoding));
		return this;
	}
	digest(output?: unknown) {
		// Bun reserves the maximum digest width for instance writes; one-shot hash uses the actual width.
		const result = hashResult(finish(this.#live(), this.#name), output ?? undefined, 64, true);
		this.#state = this.#keyed ? null : hashlib.new(this.#name);
		return result;
	}
}
