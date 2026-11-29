import * as hashlib from "py:_hashlib";
import type * as Builtins from "py:builtins";
import { codedError, determineSpecificType } from "internal:errors";
import { defineStreamProperty, redefineInOrder, webidl } from "internal:webstreams/util";
import { hashResult, inputBytes } from "internal:bun/sha256";

const sha1Size = 20;
const sha512_256Size = 32;

function unboxString(value: unknown): unknown {
	if (typeof value !== "object" || value === null) return value;
	try {
		String.prototype.valueOf.call(value);
	} catch {
		return value;
	}
	return `${value}`;
}

let isSHA1: (value: unknown) => value is SHA1;

function requireReceiver(value: unknown): void {
	if (!isSHA1(value)) {
		throw codedError("ERR_INVALID_THIS", `Expected this to be instanceof SHA1, but received ${determineSpecificType(value)}`, TypeError);
	}
}

function outputValue(value: unknown): unknown {
	const output = unboxString(value);
	if (output === undefined || typeof output === "string" || ArrayBuffer.isView(output)
		|| output instanceof ArrayBuffer || output instanceof SharedArrayBuffer) return output;
	throw codedError("ERR_INVALID_ARG_TYPE", "output must be of type string or ArrayBuffer or ArrayBufferView", TypeError);
}

interface HashState {
	update(bytes: Uint8Array): void;
	digest(): Builtins.bytes;
}

export class SHA1 {
	#state: HashState | null = hashlib.new("sha1");

	static {
		isSHA1 = (value): value is SHA1 => typeof value === "object" && value !== null && #state in value;
	}

	static get byteLength(): number { return sha1Size; }
	get byteLength(): number {
		if (!isSHA1(this)) throw new TypeError("The SHA1.byteLength getter can only be used on instances of SHA1");
		return sha1Size;
	}

	static hash(input: unknown, output?: unknown) {
		const bytes = inputBytes(unboxString(input));
		const result = outputValue(output);
		return hashResult(hashlib.new("sha1", bytes).digest(), result, sha1Size, false);
	}

	update(input: unknown): this {
		requireReceiver(this);
		const bytes = inputBytes(unboxString(input));
		this.#live("update").update(bytes);
		return this;
	}

	digest(output: unknown = undefined) {
		requireReceiver(this);
		const result = outputValue(output ?? undefined);
		const digest = hashResult(this.#live("digest again").digest(), result, sha1Size, false);
		this.#state = null;
		return digest;
	}

	#live(action: string) {
		if (this.#state === null) throw codedError("ERR_INVALID_STATE", `SHA1 hasher already digested, create a new instance to ${action}`);
		return this.#state;
	}
}

/** Hash with SHA-512/256, whose initial state differs from truncated SHA-512. */
export function sha(input: unknown, output: unknown = undefined) {
	const bytes = inputBytes(unboxString(input));
	const result = outputValue(output);
	return hashResult(hashlib.new("sha512_256", bytes).digest(), result, sha512_256Size, false);
}

defineStreamProperty(SHA1, "byteLength", { enumerable: true, configurable: false });
defineStreamProperty(SHA1, "hash", { enumerable: true, configurable: false });
redefineInOrder(SHA1.prototype, ["byteLength", "digest", "update", "constructor"], descriptor => {
	if (descriptor.value !== SHA1) {
		descriptor.enumerable = true;
		descriptor.configurable = false;
	}
});
webidl(SHA1, "SHA1", []);
