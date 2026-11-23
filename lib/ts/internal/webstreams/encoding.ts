// internal:webstreams/encoding — `TextEncoderStream` and `TextDecoderStream` (WHATWG Encoding),
// transform streams over `TextEncoder`/`TextDecoder`.

import { codedError, determineSpecificType } from "internal:errors";
import { TextDecoder } from "internal:encoding";
import { type ReadableStreamInternal, readableStreamPipeTo } from "internal:webstreams/readable";
import {
	type TransformControllerInternal,
	type TransformStreamInternal,
	createTransformStream,
	transformControllerEnqueue,
} from "internal:webstreams/transform";
import { type Dynamic, defineInspect, invalidThis, isAnyArrayBuffer, markHandled, utf8, viewBytes, webidl } from "internal:webstreams/util";

/** `TypeError [ERR_INVALID_ARG_TYPE]` for a chunk that is not a BufferSource. */
export function bufferSourceError(chunk: unknown): Error {
	return codedError("ERR_INVALID_ARG_TYPE", `The "chunk" argument must be of type BufferSource. Received ${determineSpecificType(chunk)}`, TypeError);
}

let encoderOf: (value: unknown) => TransformStreamInternal | undefined;
let decoderOf: (value: unknown) => { stream: TransformStreamInternal; decoder: TextDecoder } | undefined;

function isObject(value: unknown): value is object {
	return (typeof value === "object" && value !== null) || typeof value === "function";
}

/** The encoder transform: strings to UTF-8, keeping a high surrogate that ends a chunk for the next. */
function encoderTransform(): TransformStreamInternal {
	let pendingHigh = "";
	return createTransformStream(
		(chunk, controller) => {
			let text = pendingHigh + String(chunk);
			pendingHigh = "";
			const last = text.charCodeAt(text.length - 1);
			if (last >= 0xd800 && last <= 0xdbff) {
				pendingHigh = text[text.length - 1];
				text = text.slice(0, -1);
			}
			if (text.length > 0) transformControllerEnqueue(controller, utf8(text));
		},
		(controller) => {
			if (pendingHigh !== "") transformControllerEnqueue(controller, new Uint8Array([0xef, 0xbf, 0xbd]));
		},
	);
}

export class TextEncoderStream {
	#t: TransformStreamInternal;

	static {
		encoderOf = (value) => (isObject(value) && #t in value ? value.#t : undefined);
	}

	constructor() {
		this.#t = encoderTransform();
	}

	get encoding(): string {
		if (encoderOf(this) === undefined) throw invalidThis("TextEncoderStream");
		return "utf-8";
	}

	get readable(): Dynamic {
		const stream = encoderOf(this);
		if (stream === undefined) throw invalidThis("TextEncoderStream");
		return stream.readable.object;
	}

	get writable(): Dynamic {
		const stream = encoderOf(this);
		if (stream === undefined) throw invalidThis("TextEncoderStream");
		return stream.writable.object;
	}
}

/** The decoder transform over `decoder` (`stream: true` per chunk, a final flush). */
function decoderTransform(decoder: TextDecoder): TransformStreamInternal {
	return createTransformStream(
		(chunk, controller: TransformControllerInternal) => {
			if (!ArrayBuffer.isView(chunk) && !isAnyArrayBuffer(chunk)) throw bufferSourceError(chunk);
			const text = decoder.decode(viewBytes(chunk), { stream: true });
			if (text.length > 0) transformControllerEnqueue(controller, text);
		},
		(controller) => {
			const text = decoder.decode();
			if (text.length > 0) transformControllerEnqueue(controller, text);
		},
	);
}

/** A UTF-8 decoding of `source` (Bun's `Response.prototype.textStream`). */
export function textDecoderTransform(source: ReadableStreamInternal): ReadableStreamInternal {
	const transform = decoderTransform(new TextDecoder("utf-8"));
	markHandled(readableStreamPipeTo(source, transform.writable, false, false, false, undefined));
	return transform.readable;
}

export class TextDecoderStream {
	#d: { stream: TransformStreamInternal; decoder: TextDecoder };

	static {
		decoderOf = (value) => (isObject(value) && #d in value ? value.#d : undefined);
	}

	constructor(label: unknown = "utf-8", options: Dynamic = undefined) {
		let decoder: TextDecoder;
		try {
			decoder = new TextDecoder(label as string, options ?? {});
		} catch {
			throw codedError("ERR_ENCODING_NOT_SUPPORTED", `Unsupported encoding label "${label}"`, RangeError);
		}
		this.#d = { stream: decoderTransform(decoder), decoder };
	}

	get encoding(): string {
		const state = decoderOf(this);
		if (state === undefined) throw invalidThis("TextDecoderStream");
		return state.decoder.encoding;
	}

	get fatal(): boolean {
		const state = decoderOf(this);
		if (state === undefined) throw invalidThis("TextDecoderStream");
		return state.decoder.fatal;
	}

	get ignoreBOM(): boolean {
		const state = decoderOf(this);
		if (state === undefined) throw invalidThis("TextDecoderStream");
		return state.decoder.ignoreBOM;
	}

	get readable(): Dynamic {
		const state = decoderOf(this);
		if (state === undefined) throw invalidThis("TextDecoderStream");
		return state.stream.readable.object;
	}

	get writable(): Dynamic {
		const state = decoderOf(this);
		if (state === undefined) throw invalidThis("TextDecoderStream");
		return state.stream.writable.object;
	}
}

webidl(TextEncoderStream, "TextEncoderStream", ["encoding", "readable", "writable"]);
webidl(TextDecoderStream, "TextDecoderStream", ["encoding", "fatal", "ignoreBOM", "readable", "writable"]);

defineInspect(TextEncoderStream, (self) => {
	const stream = encoderOf(self);
	return stream === undefined ? {} : { encoding: "utf-8", readable: stream.readable.object, writable: stream.writable.object };
});
defineInspect(TextDecoderStream, (self) => {
	const state = decoderOf(self);
	return state === undefined
		? {}
		: { encoding: state.decoder.encoding, fatal: state.decoder.fatal, ignoreBOM: state.decoder.ignoreBOM, readable: state.stream.readable.object, writable: state.stream.writable.object };
});
