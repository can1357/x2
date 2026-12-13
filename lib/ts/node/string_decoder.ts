// node:string_decoder — decodes a byte stream chunk by chunk, carrying an incomplete
// character (UTF-8 sequence, UTF-16 code unit or surrogate pair, base64 triple) to the next
// chunk (lib/string_decoder.js). `end()` flushes what is left: an incomplete UTF-8 sequence
// becomes one U+FFFD, as Node prints it.

import * as codec from "internal:buffer";
import { Buffer } from "node:buffer";
import { invalidArgType, unknownEncoding } from "internal:errors";

/** Node's canonical name of a decoder encoding, or `undefined`. */
export function normalizeEncoding(enc: unknown): string | undefined {
	if (enc === undefined || enc === null || enc === "") return "utf8";
	switch (String(enc).toLowerCase()) {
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
		case "ascii":
			return "ascii";
		case "hex":
			return "hex";
		case "base64":
			return "base64";
		case "base64url":
			return "base64url";
	}
	return undefined;
}

function bytesOf(buf: unknown): Buffer {
	if (buf instanceof Buffer) return buf;
	if (ArrayBuffer.isView(buf)) return Buffer.from(buf.buffer, buf.byteOffset, buf.byteLength);
	throw invalidArgType("buf", ["Buffer", "TypedArray", "DataView"], buf);
}

export class StringDecoder {
	readonly encoding: string;
	#rest: Buffer | null = null;

	constructor(encoding?: string) {
		const normalized = normalizeEncoding(encoding);
		if (normalized === undefined) throw unknownEncoding(encoding);
		this.encoding = normalized;
	}

	/** The characters of `buf` and the bytes carried from before, keeping a trailing incomplete character. */
	write(buf: unknown): string {
		if (typeof buf === "string") return buf;
		let bytes = bytesOf(buf);
		if (this.#rest !== null) {
			bytes = Buffer.concat([this.#rest, bytes]);
			this.#rest = null;
		}
		const length = bytes.length;
		let complete = length;
		switch (this.encoding) {
			case "utf8":
				complete = codec.utf8CompleteLength(bytes, 0, length);
				break;
			case "utf16le": {
				complete = length - (length % 2);
				// A high surrogate waits for its pair.
				if (complete >= 2) {
					const unit = bytes[complete - 2] | (bytes[complete - 1] << 8);
					if (unit >= 0xd800 && unit <= 0xdbff) complete -= 2;
				}
				break;
			}
			case "base64":
			case "base64url":
				complete = length - (length % 3);
				break;
		}
		if (complete < length) this.#rest = Buffer.from(bytes.subarray(complete));
		return complete === 0 ? "" : bytes.toString(this.encoding, 0, complete);
	}

	/** What is left, after `buf` when given. */
	end(buf?: unknown): string {
		let text = buf === undefined ? "" : this.write(buf);
		const rest = this.#rest;
		this.#rest = null;
		if (rest !== null) text += rest.toString(this.encoding);
		return text;
	}

	/** The bytes of an incomplete character carried to the next `write` (Node's `lastChar` prefix). */
	get lastNeed(): number {
		const rest = this.#rest;
		if (rest === null) return 0;
		if (this.encoding === "utf8") {
			const lead = rest[0];
			const total = lead >= 0xf0 ? 4 : lead >= 0xe0 ? 3 : 2;
			return total - rest.length;
		}
		if (this.encoding === "utf16le") return rest.length % 2 === 1 ? 1 : 2;
		return 3 - rest.length;
	}

	get lastTotal(): number {
		const rest = this.#rest;
		return rest === null ? 0 : rest.length + this.lastNeed;
	}
}

export default { StringDecoder };
