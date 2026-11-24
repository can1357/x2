// Bun's fixed SHA-256 hasher uses the same native SHA-2 engine as Python hashlib.
import * as sha2 from "py:_sha2";
import type * as Builtins from "py:builtins";
import { Buffer } from "node:buffer";
import { blobBytesSync, blobInternal } from "internal:blob";
import { codedError } from "internal:errors";

function inputBytes(value: unknown): Uint8Array {
	if (typeof value === "string") return Buffer.from(value);
	if (value instanceof Uint8Array) return value;
	if (ArrayBuffer.isView(value)) return new Uint8Array(value.buffer, value.byteOffset, value.byteLength);
	if (value instanceof ArrayBuffer || value instanceof SharedArrayBuffer) return new Uint8Array(value);
	const blob = blobInternal(value);
	if (blob) {
		const bytes = blobBytesSync(blob);
		if (bytes !== null) return bytes;
		throw codedError("ERR_INVALID_ARG_TYPE", "File blob cannot be used here", TypeError);
	}
	throw codedError("ERR_INVALID_ARG_TYPE", "input must be a string, ArrayBuffer, ArrayBufferView or Blob", TypeError);
}

function result(digest: Builtins.bytes, output: unknown): Uint8Array | ArrayBuffer | ArrayBufferView | string {
	if (output === undefined) return new Uint8Array(digest);
	if (typeof output === "string") {
		if (!Buffer.isEncoding(output)) throw codedError("ERR_INVALID_ARG_VALUE", `Unknown encoding: ${output}`, TypeError);
		return Buffer.from(digest).toString(output);
	}
	const dst = ArrayBuffer.isView(output) ? new Uint8Array(output.buffer, output.byteOffset, output.byteLength)
		: output instanceof ArrayBuffer ? new Uint8Array(output) : undefined;
	if (dst === undefined) throw codedError("ERR_INVALID_ARG_TYPE", "output must be of type string or ArrayBuffer or ArrayBufferView", TypeError);
	if (dst.byteLength < 32) throw codedError("ERR_INVALID_ARG_TYPE", "TypedArray must be at least 32 bytes", TypeError);
	dst.set(digest);
	return output;
}

/** A single-use SHA-256 context; `hash` computes a digest without retaining a context. */
export class SHA256 {
	#state = sha2.sha256();
	static get byteLength(): number { return 32; }
	get byteLength(): number { return 32; }

	static hash(input: unknown, output?: unknown) {
		return result(sha2.sha256(inputBytes(input)).digest(), output);
	}

	update(input: unknown): this {
		if (this.#state === null) throw codedError("ERR_INVALID_STATE", "SHA256 hasher already digested, create a new instance to update");
		this.#state.update(inputBytes(input));
		return this;
	}

	digest(output?: unknown) {
		if (this.#state === null) throw codedError("ERR_INVALID_STATE", "SHA256 hasher already digested, create a new instance to digest again");
		const value = result(this.#state.digest(), output);
		this.#state = null;
		return value;
	}
}
