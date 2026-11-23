// node:stream/web — the WHATWG Streams classes: the same constructors as the globals, from
// `internal:web` and the compression streams' module.

import {
	ByteLengthQueuingStrategy,
	CountQueuingStrategy,
	ReadableByteStreamController,
	ReadableStream,
	ReadableStreamBYOBReader,
	ReadableStreamBYOBRequest,
	ReadableStreamDefaultController,
	ReadableStreamDefaultReader,
	TextDecoderStream,
	TextEncoderStream,
	TransformStream,
	TransformStreamDefaultController,
	WritableStream,
	WritableStreamDefaultController,
	WritableStreamDefaultWriter,
} from "internal:web";
import { CompressionStream, DecompressionStream } from "internal:webstreams/compression";

export {
	ByteLengthQueuingStrategy,
	CompressionStream,
	CountQueuingStrategy,
	DecompressionStream,
	ReadableByteStreamController,
	ReadableStream,
	ReadableStreamBYOBReader,
	ReadableStreamBYOBRequest,
	ReadableStreamDefaultController,
	ReadableStreamDefaultReader,
	TextDecoderStream,
	TextEncoderStream,
	TransformStream,
	TransformStreamDefaultController,
	WritableStream,
	WritableStreamDefaultController,
	WritableStreamDefaultWriter,
};

export default {
	ByteLengthQueuingStrategy,
	CompressionStream,
	CountQueuingStrategy,
	DecompressionStream,
	ReadableByteStreamController,
	ReadableStream,
	ReadableStreamBYOBReader,
	ReadableStreamBYOBRequest,
	ReadableStreamDefaultController,
	ReadableStreamDefaultReader,
	TextDecoderStream,
	TextEncoderStream,
	TransformStream,
	TransformStreamDefaultController,
	WritableStream,
	WritableStreamDefaultController,
	WritableStreamDefaultWriter,
};
