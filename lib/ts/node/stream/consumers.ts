// node:stream/consumers — drain Node streams, web streams, and iterables to completion.
import { Buffer } from "node:buffer";
import { Blob } from "internal:blob";
import { readAllBytes, readAllText, readableInternal } from "internal:webstreams/readable";
import { exactBuffer } from "internal:webstreams/util";

type Chunk = string | ArrayBuffer | ArrayBufferView;
type Source<T> = AsyncIterable<T> | Iterable<T>;

/** Collect chunks using Blob part semantics, retaining their order. */
export async function blob(stream: Source<unknown>): Promise<Blob> {
	const parts: unknown[] = [];
	for await (const part of stream) parts.push(part);
	return new Blob(parts);
}

/** Drain to an owned byte array. */
export async function bytes(stream: Source<unknown>): Promise<Uint8Array> {
	const web = readableInternal(stream);
	return web === undefined ? (await blob(stream)).bytes() : readAllBytes(web);
}

/** Drain to an ArrayBuffer spanning just the delivered bytes. */
export async function arrayBuffer(stream: Source<unknown>): Promise<ArrayBuffer> {
	return exactBuffer(await bytes(stream));
}

/** Drain to a Node Buffer without copying the collected ArrayBuffer. */
export async function buffer(stream: Source<unknown>): Promise<Buffer> {
	return Buffer.from(await arrayBuffer(stream));
}

/** Decode UTF-8 incrementally across byte chunks; string chunks are already decoded. */
export async function text(stream: Source<Chunk>): Promise<string> {
	const web = readableInternal(stream);
	if (web !== undefined) return readAllText(web);
	const decoder = new TextDecoder();
	let result = "";
	for await (const chunk of stream) result += typeof chunk === "string" ? chunk : decoder.decode(chunk, { stream: true });
	return result + decoder.decode();
}

/** Parse the complete UTF-8 input as JSON. */
export async function json(stream: Source<Chunk>): Promise<unknown> {
	return JSON.parse(await text(stream));
}

export default { arrayBuffer, bytes, text, json, buffer, blob };
