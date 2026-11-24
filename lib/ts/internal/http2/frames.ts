// internal:http2/frames — HTTP/2 frame headers and the frame payloads the client speaks.
//
// Everything here is pure byte work: the session feeds it a socket buffer and applies the
// results to its own state. Payload decoders that can be handed a malformed frame throw
// the protocol error RFC 9113 §5.4 requires, and the session turns that into a GOAWAY
// carrying the matching error code.
//
// x2 differences: none.

import { Buffer } from "node:buffer";
import { codedError } from "internal:errors";
import {
	ERROR_FRAME_SIZE_ERROR,
	ERROR_PROTOCOL_ERROR,
	FLAG_END_HEADERS,
	FLAG_PADDED,
	FLAG_PRIORITY,
	FRAME_CONTINUATION,
	FRAME_DATA,
	FRAME_HEADERS,
	FRAME_PING,
	FRAME_RST_STREAM,
	FRAME_SETTINGS,
	FRAME_WINDOW_UPDATE,
	MAX_FRAME_SIZE,
} from "internal:http2/constants";

/** The 9-byte frame header every frame carries (RFC 9113 §4.1). */
export const FRAME_HEADER_SIZE = 9;

/** One frame header, as parsed from the wire. */
export interface FrameHeader {
	/** Payload length in bytes, 0 to 2^24-1. */
	length: number;
	/** Frame type; unknown types are ignored by the session. */
	type: number;
	/** Frame type specific flags. */
	flags: number;
	/** The stream the frame belongs to, 0 for connection frames. */
	streamId: number;
}

/** The connection error code each protocol failure asks the GOAWAY to carry. */
const PROTOCOL_CODES = new WeakMap<Error, number>();

/** A protocol violation: `ERR_HTTP2_ERROR`, with the code to answer the peer with. */
export function protocolError(message: string, code: number = ERROR_PROTOCOL_ERROR): Error {
	const error = codedError("ERR_HTTP2_ERROR", message);
	PROTOCOL_CODES.set(error, code);
	return error;
}

/** The connection error code `error` asks for, defaulting to PROTOCOL_ERROR. */
export function errorCodeOf(error: Error): number {
	return PROTOCOL_CODES.get(error) ?? ERROR_PROTOCOL_ERROR;
}

/** Reads the frame header at `at`; the caller must have at least 9 bytes there. */
export function readFrameHeader(buffer: Buffer, at: number): FrameHeader {
	return {
		length: (buffer[at] << 16) | (buffer[at + 1] << 8) | buffer[at + 2],
		type: buffer[at + 3],
		flags: buffer[at + 4],
		streamId: buffer.readUInt32BE(at + 5) & 0x7fffffff,
	};
}

/** Serializes a frame header and its payload. */
export function writeFrame(type: number, flags: number, streamId: number, payload: Buffer): Buffer {
	const header = Buffer.allocUnsafe(FRAME_HEADER_SIZE);
	header[0] = (payload.length >>> 16) & 0xff;
	header[1] = (payload.length >>> 8) & 0xff;
	header[2] = payload.length & 0xff;
	header[3] = type;
	header[4] = flags;
	header.writeUInt32BE(streamId, 5);
	return Buffer.concat([header, payload]);
}

/** Strips a DATA payload's padding, if the PADDED flag is set (RFC 9113 §6.1). */
export function decodeData(header: FrameHeader, payload: Buffer): Buffer {
	if ((header.flags & FLAG_PADDED) === 0) return payload;
	const padding = payload[0];
	if (padding >= payload.length) throw protocolError("DATA frame padding is longer than its payload");
	return payload.subarray(1, payload.length - padding);
}

/**
 * Strips a HEADERS or CONTINUATION payload down to its header block fragment: the padding
 * and the PRIORITY fields come first (RFC 9113 §6.2, §6.10).
 */
export function decodeHeaderBlock(header: FrameHeader, payload: Buffer): Buffer {
	let at = 0;
	let end = payload.length;
	if ((header.flags & FLAG_PADDED) !== 0) {
		const padding = payload[0];
		if (padding >= payload.length) throw protocolError("HEADERS frame padding is longer than its payload");
		at = 1;
		end -= padding;
	}
	if ((header.flags & FLAG_PRIORITY) !== 0) at += 5;
	if (at > end) throw protocolError("HEADERS frame is shorter than its padding and priority");
	return payload.subarray(at, end);
}

/** Splits a header block into HEADERS and CONTINUATION frames (RFC 9113 §6.2, §6.10). */
export function encodeHeaderBlock(streamId: number, block: Buffer, endStream: boolean, maxFrameSize: number): Buffer[] {
	const frames: Buffer[] = [];
	const limit = Math.max(1, Math.min(maxFrameSize, MAX_FRAME_SIZE));
	let at = 0;
	do {
		const chunk = block.subarray(at, at + limit);
		at += chunk.length;
		const last = at >= block.length;
		const first = frames.length === 0;
		const type = first ? FRAME_HEADERS : FRAME_CONTINUATION;
		let flags = last ? FLAG_END_HEADERS : 0;
		if (first && endStream) flags |= 1;
		frames.push(writeFrame(type, flags, streamId, chunk));
	} while (at < block.length);
	return frames;
}

/** Serializes a DATA frame; the session splits payloads to the peer's maximum frame size. */
export function encodeData(streamId: number, data: Buffer, endStream: boolean): Buffer {
	return writeFrame(FRAME_DATA, endStream ? 1 : 0, streamId, data);
}

/** Serializes a SETTINGS frame; `entries` are `[identifier, value]` pairs. */
export function encodeSettings(entries: readonly (readonly [number, number])[], ack: boolean): Buffer {
	const payload = Buffer.allocUnsafe(entries.length * 6);
	entries.forEach(([id, value], index) => {
		payload.writeUInt16BE(id, index * 6);
		payload.writeUInt32BE(value, index * 6 + 2);
	});
	return writeFrame(FRAME_SETTINGS, ack ? 1 : 0, 0, payload);
}

/** Reads a SETTINGS payload as `[identifier, value]` pairs (RFC 9113 §6.5). */
export function decodeSettings(payload: Buffer): [number, number][] {
	if (payload.length % 6 !== 0) {
		throw protocolError("SETTINGS frame length is not a multiple of six", ERROR_FRAME_SIZE_ERROR);
	}
	const entries: [number, number][] = [];
	for (let at = 0; at < payload.length; at += 6) {
		entries.push([payload.readUInt16BE(at), payload.readUInt32BE(at + 2)]);
	}
	return entries;
}

/** Reads a WINDOW_UPDATE increment (RFC 9113 §6.9); zero is a stream-level error. */
export function decodeWindowUpdate(payload: Buffer): number {
	if (payload.length !== 4) throw protocolError("WINDOW_UPDATE frame length is not four", ERROR_FRAME_SIZE_ERROR);
	return payload.readUInt32BE(0) & 0x7fffffff;
}

/** Serializes a WINDOW_UPDATE frame. */
export function encodeWindowUpdate(streamId: number, increment: number): Buffer {
	const payload = Buffer.allocUnsafe(4);
	payload.writeUInt32BE(increment & 0x7fffffff, 0);
	return writeFrame(FRAME_WINDOW_UPDATE, 0, streamId, payload);
}

/** Serializes a RST_STREAM frame. */
export function encodeRstStream(streamId: number, code: number): Buffer {
	const payload = Buffer.allocUnsafe(4);
	payload.writeUInt32BE(code, 0);
	return writeFrame(FRAME_RST_STREAM, 0, streamId, payload);
}

/** Serializes a PING frame, with or without the acknowledgement flag. */
export function encodePing(payload: Buffer, ack: boolean): Buffer {
	return writeFrame(FRAME_PING, ack ? 1 : 0, 0, payload);
}

/** Serializes a GOAWAY frame (RFC 9113 §6.8). */
export function encodeGoaway(lastStreamId: number, code: number, opaque: Buffer): Buffer {
	const payload = Buffer.allocUnsafe(8 + opaque.length);
	payload.writeUInt32BE(lastStreamId & 0x7fffffff, 0);
	payload.writeUInt32BE(code, 4);
	opaque.copy(payload, 8);
	return writeFrame(7, 0, 0, payload);
}

/** Reads a GOAWAY payload: the last stream id, the error code and any debug data. */
export function decodeGoaway(payload: Buffer): { lastStreamId: number; code: number; opaque: Buffer } {
	if (payload.length < 8) throw protocolError("GOAWAY frame is shorter than eight bytes", ERROR_FRAME_SIZE_ERROR);
	return {
		lastStreamId: payload.readUInt32BE(0) & 0x7fffffff,
		code: payload.readUInt32BE(4),
		opaque: payload.subarray(8),
	};
}

/** Reads a RST_STREAM payload's error code. */
export function decodeRstStream(payload: Buffer): number {
	if (payload.length !== 4) throw protocolError("RST_STREAM frame length is not four", ERROR_FRAME_SIZE_ERROR);
	return payload.readUInt32BE(0);
}

