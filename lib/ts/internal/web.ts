// internal:web — the web platform globals built on the WHATWG Streams, File API and Fetch body
// modules, loaded together so the modules' cross-registrations (FormData parser, body owners)
// are in place before any of these classes is used. The runtime's lazy globals and
// `node:stream/web` take their classes from here; the compression streams live in
// `internal:webstreams/compression`.

export {
	ReadableByteStreamController,
	ReadableStream,
	ReadableStreamBYOBReader,
	ReadableStreamBYOBRequest,
	ReadableStreamDefaultController,
	ReadableStreamDefaultReader,
} from "internal:webstreams/readable";
export { WritableStream, WritableStreamDefaultController, WritableStreamDefaultWriter } from "internal:webstreams/writable";
export { TransformStream, TransformStreamDefaultController } from "internal:webstreams/transform";
export { ByteLengthQueuingStrategy, CountQueuingStrategy } from "internal:webstreams/strategies";
export { TextDecoderStream, TextEncoderStream } from "internal:webstreams/encoding";
export { Blob, File } from "internal:blob";
export { FormData } from "internal:fetch/form-data";
export { Headers } from "internal:fetch/headers";
export { Response } from "internal:fetch/response";
