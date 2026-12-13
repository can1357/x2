// internal:encoding — WHATWG `TextEncoder` and `TextDecoder` over the native byte codecs
// (`internal:buffer`): encoding and decoding read and write the storage of the given
// buffer objects (and Python buffer exporters) directly; only the few bytes a streaming
// decode holds back between calls are ever copied.
//
// Encodings: UTF-8, UTF-16LE, UTF-16BE, and windows-1252 (which the `latin1`/`ascii`
// labels name, as in the WHATWG Encoding Standard).

import * as codec from "internal:buffer";
import { codedError, invalidArgType } from "internal:errors";
import { ObjectDefineProperty, ObjectHasOwn, StringPrototypeReplace, StringPrototypeToLowerCase } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type Encoding = "utf-8" | "utf-16le" | "utf-16be" | "windows-1252";

const LABELS: Record<string, Encoding> = {
	"unicode-1-1-utf-8": "utf-8",
	unicode11utf8: "utf-8",
	unicode20utf8: "utf-8",
	"utf-8": "utf-8",
	utf8: "utf-8",
	"x-unicode20utf8": "utf-8",
	csunicode: "utf-16le",
	"iso-10646-ucs-2": "utf-16le",
	"ucs-2": "utf-16le",
	unicode: "utf-16le",
	unicodefeff: "utf-16le",
	"utf-16": "utf-16le",
	"utf-16le": "utf-16le",
	"unicodefffe": "utf-16be",
	"utf-16be": "utf-16be",
	"ansi_x3.4-1968": "windows-1252",
	ascii: "windows-1252",
	cp1252: "windows-1252",
	cp819: "windows-1252",
	csisolatin1: "windows-1252",
	ibm819: "windows-1252",
	"iso-8859-1": "windows-1252",
	"iso-ir-100": "windows-1252",
	"iso8859-1": "windows-1252",
	iso88591: "windows-1252",
	"iso_8859-1": "windows-1252",
	"iso_8859-1:1987": "windows-1252",
	l1: "windows-1252",
	latin1: "windows-1252",
	"us-ascii": "windows-1252",
	"windows-1252": "windows-1252",
	"x-cp1252": "windows-1252",
};

/** The bytes of a buffer source as a `Uint8Array` over the same storage. */
function byteView(data: Dynamic): Uint8Array {
	return ArrayBuffer.isView(data) ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength) : new Uint8Array(data);
}

/** A lone surrogate code unit, at any position of `text`. */
function hasLoneSurrogate(text: string): boolean {
	for (let i = 0; i < text.length; i++) {
		const unit = text.charCodeAt(i);
		if (unit >= 0xd800 && unit <= 0xdbff) {
			const next = text.charCodeAt(i + 1);
			if (next >= 0xdc00 && next <= 0xdfff) {
				i++;
				continue;
			}
			return true;
		}
		if (unit >= 0xdc00 && unit <= 0xdfff) return true;
	}
	return false;
}

export class TextEncoder {
	get encoding(): string {
		return "utf-8";
	}

	/** `encode(input = "")`: the native `textEncode`, installed below. */
	declare encode: (input?: unknown) => Uint8Array;

	encodeInto(source: string, destination: Uint8Array): { read: number; written: number } {
		const counts = codec.encodeInto(source, destination);
		if (counts !== undefined) return counts;
		const text = typeof source === "string" ? source : `${source}`;
		if (!ArrayBuffer.isView(destination)) throw new TypeError("Expected Uint8Array");
		const pair = codec.encodeUtf8Into(text, destination, 0);
		return { read: pair[0], written: pair[1] };
	}

	get [Symbol.toStringTag](): string {
		return "TextEncoder";
	}
}

ObjectDefineProperty(TextEncoder.prototype, "encode", {
	value: codec.textEncode,
	writable: true,
	enumerable: true,
	configurable: true,
});

export class TextDecoder {
	#encoding: Encoding;
	#fatal: boolean;
	#ignoreBOM: boolean;
	/** The bytes a streaming decode held back (an incomplete sequence), or `null`. */
	#pending: Uint8Array | null = null;
	/** Whether output was produced since the stream started (the BOM is only stripped before). */
	#started = false;
	/** The `decodeWhole` mode: encoding (0 UTF-8, 1 UTF-16LE, 2 UTF-16BE, 3 windows-1252),
	 * then 4 for `fatal` and 8 for `ignoreBOM`. */
	#mode: number;

	constructor(label: unknown = "utf-8", options: { fatal?: boolean; ignoreBOM?: boolean } = {}) {
		const name = StringPrototypeToLowerCase(StringPrototypeReplace(String(label), /^[\t\n\f\r ]+|[\t\n\f\r ]+$/g, ""));
		const encoding = ObjectHasOwn(LABELS, name) ? LABELS[name] : undefined;
		if (encoding === undefined) {
			throw codedError("ERR_ENCODING_NOT_SUPPORTED", `The "${label}" encoding is not supported`, RangeError);
		}
		this.#encoding = encoding;
		this.#fatal = Boolean(options?.fatal);
		this.#ignoreBOM = Boolean(options?.ignoreBOM);
		const kind = encoding === "utf-8" ? 0 : encoding === "utf-16le" ? 1 : encoding === "utf-16be" ? 2 : 3;
		this.#mode = kind | (this.#fatal ? 4 : 0) | (this.#ignoreBOM ? 8 : 0);
	}

	get encoding(): string {
		return this.#encoding;
	}

	get fatal(): boolean {
		return this.#fatal;
	}

	get ignoreBOM(): boolean {
		return this.#ignoreBOM;
	}

	decode(input: unknown = undefined, options?: { stream?: boolean }): string {
		// A whole decode outside a stream, in one native call when the input is a buffer
		// source and nothing needs raising.
		if (options === undefined && this.#pending === null && !this.#started) {
			const whole = codec.decodeWhole(input, this.#mode);
			if (whole !== undefined) return whole;
		}
		const source = ArrayBuffer.isView(input) || input instanceof ArrayBuffer || input instanceof SharedArrayBuffer;
		if (input !== undefined && !source) {
			throw invalidArgType("input", ["an instance of ArrayBuffer", "an instance of ArrayBufferView"], input);
		}
		const stream = !!options?.stream;
		let data: Dynamic = input === undefined ? new Uint8Array(0) : input;
		const pending = this.#pending;
		if (!stream && pending === null && !this.#started && !this.#fatal && this.#encoding === "utf-8") {
			return codec.decodeUtf8(data, 0, undefined, false, !this.#ignoreBOM);
		}
		if (pending !== null) {
			const view = byteView(data);
			const joined = new Uint8Array(pending.length + view.length);
			joined.set(pending);
			joined.set(view, pending.length);
			data = joined;
		}
		this.#pending = null;
		const length: number = data.byteLength;
		let end = length;
		if (stream) {
			end = this.#completeLength(data, length);
			if (end < length) this.#pending = byteView(data).slice(end);
		}
		let out: string;
		try {
			out = this.#decodeRange(data, end);
		} catch (error) {
			this.#started = false;
			throw error;
		}
		if (out.length > 0 && !this.#started) {
			this.#started = true;
			if (!this.#ignoreBOM && this.#encoding !== "windows-1252" && out.charCodeAt(0) === 0xfeff) out = out.slice(1);
		}
		if (!stream) this.#started = false;
		return out;
	}

	/** The bytes of `data[0, length)` that end on a whole character, for a streaming decode. */
	#completeLength(data: Dynamic, length: number): number {
		switch (this.#encoding) {
			case "utf-8":
				return codec.utf8CompleteLength(data, 0, length);
			case "windows-1252":
				return length;
			default: {
				let end = length - (length % 2);
				if (end >= 2) {
					const view = byteView(data);
					const unit =
						this.#encoding === "utf-16be"
							? view[end - 2] * 256 + view[end - 1]
							: view[end - 2] + view[end - 1] * 256;
					if (unit >= 0xd800 && unit <= 0xdbff) end -= 2;
				}
				return end;
			}
		}
	}

	#invalid(): Error {
		return codedError(
			"ERR_ENCODING_INVALID_ENCODED_DATA",
			`The encoded data was not valid for encoding ${this.#encoding}`,
			TypeError,
		);
	}

	/** Decodes `data[0, end)`; malformed input is U+FFFD, or a `TypeError` when fatal. */
	#decodeRange(data: Dynamic, end: number): string {
		switch (this.#encoding) {
			case "utf-8":
				if (!this.#fatal) return codec.decodeUtf8(data, 0, end, false, false);
				try {
					return codec.decodeUtf8(data, 0, end, true, false);
				} catch {
					throw this.#invalid();
				}
			case "windows-1252":
				return codec.decodeWindows1252(data, 0, end);
			default: {
				const decode = this.#encoding === "utf-16be" ? codec.decodeUtf16be : codec.decodeUtf16le;
				const odd = end % 2 === 1;
				const text: string = decode(data, 0, end, !this.#fatal);
				if (this.#fatal && (odd || hasLoneSurrogate(text))) throw this.#invalid();
				return text;
			}
		}
	}

	get [Symbol.toStringTag](): string {
		return "TextDecoder";
	}
}

export default { TextEncoder, TextDecoder };
