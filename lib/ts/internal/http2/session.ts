// internal:http2/session — the client half of HTTP/2: sessions, streams and `connect`.
//
// One `ClientHttp2Session` owns one socket and multiplexes `ClientHttp2Stream`s over it.
// The session parses frames as they arrive, applies the peer's SETTINGS, drives HPACK and
// runs both directions of flow control; each stream is a `Duplex` whose writable side
// becomes DATA frames and whose readable side carries the response body.
//
// Failure modes: a frame that violates RFC 9113 throws a protocol error, which the session
// answers with GOAWAY and then destroys itself with; a stream the peer resets is destroyed
// with `ERR_HTTP2_STREAM_ERROR` naming the reset code; a header block that does not
// decompress destroys the session with `ERR_HTTP2_COMPRESSION_ERROR`.
//
// x2 differences: no server push (a PUSH_PROMISE is refused with RST_STREAM), no
// `session.state`/`stream.state` introspection, no priority signalling beyond parsing the
// fields out of the frames that carry them, and `request()` takes a headers object only.

import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import * as net from "node:net";
import { Duplex } from "node:stream";
import * as tls from "node:tls";
import { nextTick } from "internal:loop";
import { codedError, invalidArgType } from "internal:errors";
import { validateAbortSignal } from "internal:validators";
import {
	CONNECTION_PREFACE,
	DEFAULT_HEADER_LIST_SIZE,
	DEFAULT_HEADER_TABLE_SIZE,
	DEFAULT_MAX_FRAME_SIZE,
	DEFAULT_WINDOW_SIZE,
	ERROR_CANCEL,
	ERROR_CODE_NAMES,
	ERROR_FLOW_CONTROL_ERROR,
	ERROR_FRAME_SIZE_ERROR,
	ERROR_INTERNAL_ERROR,
	ERROR_NO_ERROR,
	ERROR_REFUSED_STREAM,
	FLAG_ACK,
	FLAG_END_HEADERS,
	FLAG_END_STREAM,
	FRAME_CONTINUATION,
	FRAME_DATA,
	FRAME_GOAWAY,
	FRAME_HEADERS,
	FRAME_PING,
	FRAME_PUSH_PROMISE,
	FRAME_RST_STREAM,
	FRAME_SETTINGS,
	FRAME_WINDOW_UPDATE,
	HEADER_AUTHORITY,
	HEADER_COOKIE,
	HEADER_HOST,
	HEADER_METHOD,
	HEADER_PATH,
	HEADER_PROTOCOL,
	HEADER_SCHEME,
	HEADER_SET_COOKIE,
	HEADER_STATUS,
	HEADER_TE,
	MAX_FRAME_SIZE,
	MAX_STREAM_ID,
	MAX_WINDOW_SIZE,
	SETTINGS_ENABLE_CONNECT_PROTOCOL,
	SETTINGS_ENABLE_PUSH,
	SETTINGS_HEADER_TABLE_SIZE,
	SETTINGS_INITIAL_WINDOW_SIZE,
	SETTINGS_MAX_CONCURRENT_STREAMS,
	SETTINGS_MAX_FRAME_SIZE,
	SETTINGS_MAX_HEADER_LIST_SIZE,
} from "internal:http2/constants";
import {
	decodeData,
	decodeGoaway,
	decodeHeaderBlock,
	decodeRstStream,
	decodeSettings,
	decodeWindowUpdate,
	encodeData,
	encodeGoaway,
	encodeHeaderBlock,
	encodePing,
	encodeRstStream,
	encodeSettings,
	encodeWindowUpdate,
	errorCodeOf,
	FRAME_HEADER_SIZE,
	protocolError,
	readFrameHeader,
	type FrameHeader,
} from "internal:http2/frames";
import { encodeHeaderFields, HpackDecoder, type HeaderPair } from "internal:http2/hpack";
import { SafeSetOf } from "internal:primordials";

/** A JS value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (error?: Dynamic) => void;

/** Header names HTTP/2 forbids because they describe an HTTP/1.1 connection. */
const CONNECTION_HEADERS = SafeSetOf([
	"connection",
	"keep-alive",
	"proxy-connection",
	"transfer-encoding",
	"upgrade",
	"http2-settings",
]);

/** Pseudo-headers a request may carry (RFC 9113 §8.3). */
const REQUEST_PSEUDO_HEADERS = SafeSetOf([HEADER_METHOD, HEADER_SCHEME, HEADER_AUTHORITY, HEADER_PATH, HEADER_PROTOCOL]);

/** Header names that may appear at most once in a request. */
const SINGLE_VALUE_FIELDS = SafeSetOf([
	":status",
	":method",
	":authority",
	":scheme",
	":path",
	":protocol",
	"access-control-allow-credentials",
	"access-control-max-age",
	"access-control-request-method",
	"age",
	"authorization",
	"content-encoding",
	"content-language",
	"content-length",
	"content-location",
	"content-md5",
	"content-range",
	"content-type",
	"date",
	"dnt",
	"etag",
	"expires",
	"from",
	"host",
	"if-match",
	"if-modified-since",
	"if-none-match",
	"if-range",
	"if-unmodified-since",
	"last-modified",
	"location",
	"max-forwards",
	"proxy-authorization",
	"range",
	"referer",
	"retry-after",
	"tk",
	"upgrade-insecure-requests",
	"user-agent",
	"x-content-type-options",
]);

/** Methods whose payload has no meaning, so the request stream ends with its headers. */
const NO_PAYLOAD_METHODS = SafeSetOf(["DELETE", "GET", "HEAD"]);

/** A request header name, as HPACK's token rule spells it (lower case, no separators). */
const HEADER_TOKEN = /^[!#$%&'*+\-.^_`|~0-9a-z]+$/;

/** The settings this side advertises; the defaults, sent as an empty SETTINGS frame. */
const LOCAL_SETTINGS: Record<string, number> = {
	headerTableSize: DEFAULT_HEADER_TABLE_SIZE,
	enablePush: 0,
	initialWindowSize: DEFAULT_WINDOW_SIZE,
	maxFrameSize: DEFAULT_MAX_FRAME_SIZE,
	maxConcurrentStreams: 4294967295,
	maxHeaderListSize: DEFAULT_HEADER_LIST_SIZE,
	enableConnectProtocol: 0,
};

/** The peer's settings before its SETTINGS frame arrives (RFC 9113 §6.5.2). */
const REMOTE_SETTINGS: Record<string, number> = {
	headerTableSize: DEFAULT_HEADER_TABLE_SIZE,
	enablePush: 1,
	initialWindowSize: DEFAULT_WINDOW_SIZE,
	maxFrameSize: DEFAULT_MAX_FRAME_SIZE,
	maxConcurrentStreams: 4294967295,
	maxHeaderListSize: DEFAULT_HEADER_LIST_SIZE,
	enableConnectProtocol: 0,
};

/** Maps a SETTINGS identifier to the property name `remoteSettings` reports it as. */
const SETTING_NAMES: Record<string, string> = {
	[SETTINGS_HEADER_TABLE_SIZE]: "headerTableSize",
	[SETTINGS_ENABLE_PUSH]: "enablePush",
	[SETTINGS_MAX_CONCURRENT_STREAMS]: "maxConcurrentStreams",
	[SETTINGS_INITIAL_WINDOW_SIZE]: "initialWindowSize",
	[SETTINGS_MAX_FRAME_SIZE]: "maxFrameSize",
	[SETTINGS_MAX_HEADER_LIST_SIZE]: "maxHeaderListSize",
	[SETTINGS_ENABLE_CONNECT_PROTOCOL]: "enableConnectProtocol",
};

/** `http2.sensitiveHeaders`: marks header names that must never be indexed. */
export const sensitiveHeaders: symbol = Symbol("sensitiveHeaders");

/** Response headers as the `response`, `headers` and `trailers` events deliver them. */
export type IncomingHeaders = Record<string, Dynamic>;

/** A request's headers, which may carry the sensitive-header marker under its symbol. */
export type OutgoingHeaders = Record<string, Dynamic>;

/**
 * The Node-shaped settings object: `settings` with every other setting at its default and
 * the boolean settings as booleans.
 */
function settingsObject(settings: Record<string, number>): IncomingHeaders {
	return {
		headerTableSize: settings.headerTableSize,
		enablePush: settings.enablePush !== 0,
		initialWindowSize: settings.initialWindowSize,
		maxFrameSize: settings.maxFrameSize,
		maxConcurrentStreams: settings.maxConcurrentStreams,
		maxHeaderListSize: settings.maxHeaderListSize,
		maxHeaderSize: settings.maxHeaderListSize,
		enableConnectProtocol: settings.enableConnectProtocol !== 0,
	};
}

/** Turns decoded header fields into the object the response events carry. */
function headerObject(fields: readonly HeaderPair[]): IncomingHeaders {
	const headers: IncomingHeaders = {};
	for (const [name, value] of fields) {
		if (name === HEADER_STATUS) {
			headers[name] = Number.parseInt(value, 10) || 0;
			continue;
		}
		const existing = headers[name];
		if (existing === undefined) {
			headers[name] = name === HEADER_SET_COOKIE ? [value] : value;
			continue;
		}
		if (name === HEADER_COOKIE) headers[name] = `${existing}; ${value}`;
		else if (name === HEADER_SET_COOKIE) (existing as string[]).push(value);
		else if (!SINGLE_VALUE_FIELDS.has(name)) headers[name] = `${existing}, ${value}`;
	}
	return headers;
}

/** Validates one outgoing header name and value, or throws the error Node throws. */
function checkHeader(name: string, value: string): void {
	if (/[\0\r\n]/.test(value)) {
		throw codedError("ERR_HTTP2_INVALID_HEADER_VALUE", `Invalid value "${value}" for header "${name}"`, TypeError);
	}
	if (name.startsWith(":")) {
		if (!REQUEST_PSEUDO_HEADERS.has(name)) {
			throw codedError(
				"ERR_HTTP2_INVALID_PSEUDOHEADER",
				`"${name}" is an invalid pseudoheader or is used incorrectly`,
				TypeError,
			);
		}
		return;
	}
	if (!HEADER_TOKEN.test(name)) {
		throw codedError("ERR_INVALID_HTTP_TOKEN", `Header name must be a valid HTTP token ["${name}"]`, TypeError);
	}
	if (CONNECTION_HEADERS.has(name) || (name === HEADER_TE && value !== "trailers")) {
		throw codedError(
			"ERR_HTTP2_INVALID_CONNECTION_HEADERS",
			`HTTP/1 Connection specific headers are forbidden: "${name}"`,
			TypeError,
		);
	}
}

/** The error a reset stream is destroyed with, named as Node names the reset code. */
function streamError(code: number): Error {
	return codedError("ERR_HTTP2_STREAM_ERROR", `Stream closed with error code ${ERROR_CODE_NAMES[code] ?? code}`);
}

/** A header block whose HEADERS frame has arrived but whose END_HEADERS has not. */
interface PendingHeaderBlock {
	streamId: number;
	flags: number;
	parts: Buffer[];
}

/** One queued request body chunk waiting for flow-control window to be written. */
interface PendingData {
	chunk: Buffer;
	offset: number;
	callback: Callback;
}

/**
 * A client HTTP/2 stream: a `Duplex` whose writable side becomes DATA frames and whose
 * readable side carries the response body. The session owns it and calls the `_handle*`
 * and `_assignId` methods; everything else is the public Node surface.
 */
export class ClientHttp2Stream extends Duplex {
	#session: ClientHttp2Session;
	#id: number | undefined;
	/** A response HEADERS has arrived, so later header blocks are trailers or 1xx. */
	#receivedResponse = false;
	/** The peer ended the stream, so its readable side is done. */
	#remoteEnded = false;
	/** The request HEADERS carried END_STREAM, so no DATA frame may follow. */
	#requestEnded = false;
	/** `options.waitForTrailers`: the local side waits for `sendTrailers` before ending. */
	#wantTrailers: boolean;
	/** The trailers may be sent now, i.e. `wantTrailers` has been emitted. */
	#trailersReady = false;
	#sentTrailers: IncomingHeaders | undefined;
	#sentHeaders: IncomingHeaders | undefined;
	#rstCode = ERROR_NO_ERROR;
	#aborted = false;
	#closed = false;
	#endAfterHeaders = false;
	/** Bytes of window this stream may still send. */
	#sendWindow = DEFAULT_WINDOW_SIZE;
	/** Bytes of window the peer may still send before it must wait for a WINDOW_UPDATE. */
	#receiveWindow = DEFAULT_WINDOW_SIZE;
	/** Chunks the writable side handed us, oldest first. */
	#outbound: PendingData[] = [];
	/** True while `#flushData` runs: a write callback can synchronously queue the next chunk. */
	#flushing = false;
	/** Bytes received from the peer but not yet given back as a WINDOW_UPDATE. */
	#unreported = 0;
	/** Set by `_final`; called once the request body has left the socket. */
	#finalCallback: Callback | undefined;
	#timeout: Dynamic;

	/**
	 * Creates the stream in the shape Node uses: half-open (the peer may end while the
	 * request is still being written), no string decoding, and self-destruction left to
	 * `#maybeDestroy` so both sides finish before the stream closes.
	 */
	constructor(session: ClientHttp2Session, options: Dynamic) {
		super({ allowHalfOpen: true, decodeStrings: false, autoDestroy: false });
		this.#session = session;
		this.#wantTrailers = !!options.waitForTrailers;
		this.on("end", () => this.#maybeDestroy());
		this.on("finish", () => this.#maybeDestroy());
	}

	/** The stream's identifier, or `undefined` while the session is still connecting. */
	get id(): number | undefined {
		return this.#id;
	}

	/** The session that owns this stream. */
	get session(): ClientHttp2Session {
		return this.#session;
	}

	/** True until the session is connected and the stream has an identifier. */
	get pending(): boolean {
		return this.#id === undefined;
	}

	/** The headers this request was created with. */
	get sentHeaders(): IncomingHeaders | undefined {
		return this.#sentHeaders;
	}

	/** The trailers `sendTrailers` was given. */
	get sentTrailers(): IncomingHeaders | undefined {
		return this.#sentTrailers;
	}

	/** The peer's error code for this stream, or `NGHTTP2_NO_ERROR`. */
	get rstCode(): number {
		return this.#rstCode;
	}

	/** True when the stream was closed by a reset rather than by ending normally. */
	get aborted(): boolean {
		return this.#aborted;
	}

	/** True once the stream is closed in both directions. */
	get closed(): boolean {
		return this.#closed;
	}

	/** True when the response's HEADERS ended the stream, so no body follows. */
	get endAfterHeaders(): boolean {
		return this.#endAfterHeaders;
	}

	/** True once the request headers have been sent. */
	get headersSent(): boolean {
		return this.#id !== undefined;
	}

	/** Queues a chunk of request body; the session writes it as window allows. */
	_write(chunk: Dynamic, encoding: string, callback: Callback): void {
		if (this.#closed || this.destroyed) {
			callback(codedError("ERR_HTTP2_INVALID_STREAM", "The stream has been destroyed"));
			return;
		}
		const data = typeof chunk === "string" ? Buffer.from(chunk, encoding as BufferEncoding) : Buffer.from(chunk);
		this.#outbound.push({ chunk: data, offset: 0, callback });
		this.#flushData();
	}

	/** Ends the request body, sending END_STREAM once everything queued has been written. */
	_final(callback: Callback): void {
		this.#finalCallback = callback;
		this.#flushData();
	}

	/** Gives the peer back the window the readable side consumed while it was full. */
	_read(): void {
		this.#reportConsumed();
	}

	/** Closes the stream: RST_STREAM to the peer, then both Duplex sides. */
	close(code: number = ERROR_NO_ERROR, callback?: Callback): void {
		if (callback !== undefined) this.once("close", callback);
		if (this.#closed || this.destroyed) return;
		this.#session._sendRstStream(this, code);
		this.#closeStream(code);
		this.destroy();
	}

	/** Sends the trailers for a request created with `waitForTrailers`. */
	sendTrailers(headers: OutgoingHeaders): void {
		if (this.destroyed || this.#closed) {
			throw codedError("ERR_HTTP2_INVALID_STREAM", "The stream has been destroyed");
		}
		if (this.#sentTrailers !== undefined) {
			throw codedError("ERR_HTTP2_TRAILERS_ALREADY_SENT", "Trailing headers have already been sent");
		}
		if (!this.#trailersReady) {
			throw codedError(
				"ERR_HTTP2_TRAILERS_NOT_READY",
				"Trailing headers cannot be sent until after the wantTrailers event is emitted",
			);
		}
		const fields: HeaderPair[] = [];
		for (const name in headers) {
			const value = headers[name];
			if (value === undefined || name === "") continue;
			const field = name.toLowerCase();
			if (field.startsWith(":")) {
				throw codedError(
					"ERR_HTTP2_INVALID_PSEUDOHEADER",
					`"${field}" is an invalid pseudoheader or is used incorrectly`,
					TypeError,
				);
			}
			checkHeader(field, String(value));
			fields.push([field, String(value)]);
		}
		this.#sentTrailers = headers;
		this.#session._sendTrailers(this, fields);
		const callback = this.#finalCallback;
		this.#finalCallback = undefined;
		if (callback) callback();
	}

	/** Sets the idle timeout for this stream. */
	setTimeout(milliseconds: number, callback?: () => void): this {
		this.#clearTimeout();
		if (callback) this.once("timeout", callback);
		if (milliseconds > 0) {
			this.#timeout = setTimeout(() => {
				if (!this.destroyed) this.emit("timeout");
			}, milliseconds);
			if (this.#timeout.unref) this.#timeout.unref();
		}
		return this;
	}

	/** Releases the stream, resetting it first if the peer has not already done so. */
	_destroy(error: Dynamic, callback: Callback): void {
		this.#clearTimeout();
		if (!this.#closed) {
			const code =
				error == null
					? this.#rstCode
					: (error as Dynamic).code === "ABORT_ERR"
						? ERROR_CANCEL
						: ERROR_INTERNAL_ERROR;
			this.#session._sendRstStream(this, code);
			this.#closeStream(code);
		}
		this.#session._forgetStream(this);
		if (error == null && !this.#remoteEnded) this.push(null);
		callback(error);
	}

	/** Cancels the stream's idle timer, if it has one. */
	#clearTimeout(): void {
		clearTimeout(this.#timeout);
		this.#timeout = undefined;
	}

	/** Marks the stream closed with `code`, aborting the writable side if it is still open. */
	#closeStream(code: number): void {
		this.#closed = true;
		this.#rstCode = code;
		if (!this.writableEnded) {
			if (!this.#aborted) {
				this.#aborted = true;
				this.emit("aborted");
			}
			this.end();
		}
	}

	/** Destroys the stream once both sides are done, the way Node's `[kMaybeDestroy]` does. */
	#maybeDestroy(): void {
		if (this.destroyed || !this.#closed) return;
		if (!this.readableEnded || !this.writableFinished) return;
		this.destroy();
	}

	/**
	 * Sends as much queued body as both flow-control windows allow. A chunk's callback can
	 * synchronously queue the next write, so a re-entrant call returns and the outer loop
	 * picks the new chunk up instead.
	 */
	#flushData(): void {
		if (this.#flushing || this.#id === undefined || this.destroyed || this.#closed) return;
		this.#flushing = true;
		try {
			while (this.#outbound.length > 0) {
				const allowed = Math.min(
					this.#sendWindow,
					this.#session._connectionSendWindow(),
					this.#session._peerMaxFrameSize(),
				);
				if (allowed <= 0) return;
				const entry = this.#outbound[0];
				const size = Math.min(allowed, entry.chunk.length - entry.offset);
				const last = size === entry.chunk.length - entry.offset;
				const endStream =
					last && this.#outbound.length === 1 && this.#finalCallback !== undefined && !this.#wantTrailers;
				this.#session._sendFrame(encodeData(this.#id, entry.chunk.subarray(entry.offset, entry.offset + size), endStream));
				entry.offset += size;
				this.#sendWindow -= size;
				this.#session._spendConnectionWindow(size);
				if (last) {
					this.#outbound.shift();
					entry.callback();
				}
				if (endStream) {
					this.#finishWrite();
					return;
				}
			}
			this.#finishWrite();
		} finally {
			this.#flushing = false;
		}
	}

	/** Ends the request body once nothing is queued: trailers, or an empty DATA frame. */
	#finishWrite(): void {
		const callback = this.#finalCallback;
		if (callback === undefined) return;
		this.#finalCallback = undefined;
		if (this.#wantTrailers) {
			this.#trailersReady = true;
			this.#finalCallback = callback;
			this.emit("wantTrailers");
			// Without a listener that sends trailers, the stream ends with an empty block.
			if (this.#sentTrailers === undefined) this.sendTrailers({});
			return;
		}
		if (this.#id !== undefined && !this.#requestEnded) {
			this.#session._sendFrame(encodeData(this.#id, Buffer.alloc(0), true));
		}
		callback();
	}

	/** Gives the peer back the window of the bytes the readable side consumed. */
	#reportConsumed(): void {
		if (this.#unreported === 0) return;
		const reported = this.#unreported;
		this.#unreported = 0;
		this.#receiveWindow += reported;
		this.#session._reportConsumed(this.#id, reported);
	}

	/**
	 * The session's identifier for this stream, assigned when the request goes out. The
	 * request may have been ended before the session was ready, so the body that is already
	 * queued goes out now and the writable finishes here.
	 */
	_assignId(id: number, requestEnded: boolean): void {
		this.#id = id;
		this.#requestEnded = requestEnded;
		this.emit("ready");
		this.#flushData();
	}

	/** The headers this request was created with, kept so `sentHeaders` reports them. */
	_setSentHeaders(headers: IncomingHeaders): void {
		this.#sentHeaders = headers;
	}

	/** Handles a decoded response, informational or trailer header block. */
	_handleHeaders(fields: readonly HeaderPair[], flags: number): void {
		const headers = headerObject(fields);
		const endOfStream = (flags & FLAG_END_STREAM) !== 0;
		const status = headers[HEADER_STATUS];
		let event: string;
		if (!this.#receivedResponse) {
			event = !endOfStream && typeof status === "number" && status >= 100 && status < 200 ? "headers" : "response";
			if (event === "response") {
				this.#receivedResponse = true;
				if (endOfStream) this.#endAfterHeaders = true;
			}
		} else if (typeof status === "number" && status >= 200) {
			event = "response";
		} else {
			event = endOfStream ? "trailers" : "headers";
		}
		nextTick(() => {
			if (!this.destroyed) this.emit(event, headers, flags);
		});
		if (endOfStream) this._handleEnd();
	}

	/**
	 * Hands a DATA payload to the readable side and gives its window back to the peer. The
	 * push waits for the next tick, so a response's `response` event (also a next tick,
	 * scheduled first) is emitted before its first `data`.
	 */
	_handleData(payload: Buffer, consumed: number): void {
		this.#receiveWindow -= consumed;
		if (this.#receiveWindow < 0) {
			throw protocolError(`stream ${this.#id} flow control window exceeded`, ERROR_FLOW_CONTROL_ERROR);
		}
		this.#unreported += consumed;
		if (payload.length === 0) {
			this.#reportConsumed();
			return;
		}
		nextTick(() => {
			if (this.destroyed) return;
			if (!this.push(payload)) {
				// The readable side is full: hold the window back until `_read` drains it.
				return;
			}
			this.#reportConsumed();
		});
	}

	/** The peer reset this stream: close it with `code`. */
	_handleRstStream(code: number): void {
		if (this.#closed) return;
		this.#closeStream(code);
		if (!this.#remoteEnded) this.push(null);
		this.destroy(code === ERROR_NO_ERROR || code === ERROR_CANCEL ? undefined : streamError(code));
	}

	/** The peer opened window for this stream; resume any queued body. */
	_handleWindowUpdate(increment: number): void {
		this.#sendWindow += increment;
		this.#flushData();
	}

	/** The connection's window grew; resume any queued body. */
	_handleConnectionWindow(): void {
		this.#flushData();
	}

	/** The peer's SETTINGS changed this stream's send window by `delta`. */
	_handleSettingsWindow(delta: number): void {
		this.#sendWindow += delta;
		this.#flushData();
	}

	/** The session is going away: close the stream, failing it when `error` is set. */
	_handleSessionClose(error?: Dynamic): void {
		if (!this.#closed) this.#closeStream(this.#rstCode);
		if (!this.#remoteEnded) this.push(null);
		this.destroy(error);
	}

	/** The peer ended the stream: close it, then finish the readable side after its data. */
	_handleEnd(): void {
		if (!this.#closed) this.#closeStream(ERROR_NO_ERROR);
		nextTick(() => this._endReadable());
	}

	/** Marks the readable side ended and destroys the stream when both sides are done. */
	_endReadable(): void {
		this.#remoteEnded = true;
		this.push(null);
		this.#maybeDestroy();
	}
}

/**
 * A client HTTP/2 session over one socket: it sends the connection preface, keeps the
 * peer's settings, multiplexes streams and owns the HPACK decoder.
 */
export class ClientHttp2Session extends EventEmitter {
	#socket: Dynamic;
	#protocol: string;
	#authority: string;
	#encrypted: boolean;
	#connecting = true;
	#closed = false;
	#destroyed = false;
	#closeEmitted = false;
	#error: Dynamic;
	#streams = new Map<number, ClientHttp2Stream>();
	#pendingRequests: ClientHttp2Stream[] = [];
	#nextStreamId = 1;
	#decoder = new HpackDecoder();
	#remoteSettings: Record<string, number> = { ...REMOTE_SETTINGS };
	#input = Buffer.alloc(0);
	#pendingHeader: PendingHeaderBlock | undefined;
	#outbound: Buffer[] = [];
	#socketBlocked = false;
	#receiveWindow = DEFAULT_WINDOW_SIZE;
	#sendWindow = DEFAULT_WINDOW_SIZE;
	#pings = new Map<string, Callback>();
	#settingsCallbacks: Callback[] = [];
	#timeout: Dynamic;

	/**
	 * Wires the session to an already created socket: `options` supplies the sensitive
	 * header names, `protocol` the request scheme and `authority` the default `:authority`.
	 * The socket may still be connecting, in which case the preface waits for it.
	 */
	constructor(options: Dynamic, socket: Dynamic, protocol: string, authority: string) {
		super();
		this.#socket = socket;
		this.#protocol = protocol;
		this.#authority = authority;
		this.#encrypted = socket.encrypted === true;

		socket.on("data", (chunk: Buffer) => this.#onData(chunk));
		socket.on("error", (error: Dynamic) => this.#teardown(error));
		socket.on("timeout", () => this.emit("timeout"));
		socket.on("close", () => this.#onSocketClose());
		socket.on("drain", () => {
			this.#socketBlocked = false;
			this.#flushOutbound();
		});
		if (typeof socket.setNoDelay === "function") socket.setNoDelay();

		const ready = () => this.#onReady();
		if (socket.connecting || socket.secureConnecting) socket.once(this.#encrypted ? "secureConnect" : "connect", ready);
		else ready();
	}

	/** The socket this session speaks HTTP/2 on. */
	get socket(): Dynamic {
		return this.#socket;
	}

	/** True for a TLS session, false for a cleartext (h2c) one. */
	get encrypted(): boolean {
		return this.#encrypted;
	}

	/** The negotiated ALPN protocol: `h2` for TLS, `h2c` for cleartext. */
	get alpnProtocol(): string | false {
		// Read live: the constructor runs before the TLS handshake selects a protocol.
		return this.#encrypted ? (this.#socket.alpnProtocol ?? false) : "h2c";
	}

	/** True until the socket is connected and the preface has been sent. */
	get connecting(): boolean {
		return this.#connecting;
	}

	/** True once `close()` has been called or a GOAWAY has been received. */
	get closed(): boolean {
		return this.#closed;
	}

	/** True once the session can no longer be used. */
	get destroyed(): boolean {
		return this.#destroyed;
	}

	/** The peer's settings, with defaults for anything it has not sent. */
	get remoteSettings(): IncomingHeaders {
		return settingsObject(this.#remoteSettings);
	}

	/** This side's settings, as the SETTINGS frame advertised them. */
	get localSettings(): IncomingHeaders {
		return settingsObject(LOCAL_SETTINGS);
	}

	/** Opens a request stream and sends its headers once the session is ready. */
	request(headersParam?: Dynamic, options: Dynamic = {}): ClientHttp2Stream {
		if (this.#destroyed) throw codedError("ERR_HTTP2_INVALID_SESSION", "The session has been destroyed");
		if (this.#closed) {
			throw codedError("ERR_HTTP2_GOAWAY_SESSION", "New streams cannot be created after receiving a GOAWAY");
		}
		if (headersParam !== undefined && (headersParam === null || typeof headersParam !== "object" || Array.isArray(headersParam))) {
			throw invalidArgType("headers", ["Object"], headersParam);
		}
		const headers: OutgoingHeaders = { ...(headersParam ?? {}) };
		if (headers[HEADER_METHOD] === undefined) headers[HEADER_METHOD] = "GET";
		const method = String(headers[HEADER_METHOD]);
		if (method === "CONNECT" && headers[HEADER_PROTOCOL] === undefined) {
			if (headers[HEADER_AUTHORITY] === undefined) {
				throw codedError("ERR_HTTP2_CONNECT_AUTHORITY", ":authority header is required for CONNECT requests");
			}
			if (headers[HEADER_SCHEME] !== undefined) {
				throw codedError("ERR_HTTP2_CONNECT_SCHEME", "The :scheme header is forbidden for CONNECT requests");
			}
			if (headers[HEADER_PATH] !== undefined) {
				throw codedError("ERR_HTTP2_CONNECT_PATH", "The :path header is forbidden for CONNECT requests");
			}
		} else {
			if (headers[HEADER_AUTHORITY] === undefined && headers[HEADER_HOST] === undefined) {
				headers[HEADER_AUTHORITY] = this.#authority;
			}
			if (headers[HEADER_SCHEME] === undefined) headers[HEADER_SCHEME] = this.#protocol.slice(0, -1);
			if (headers[HEADER_PATH] === undefined) headers[HEADER_PATH] = "/";
		}
		const settings = { ...options };
		if (settings.endStream === undefined) settings.endStream = NO_PAYLOAD_METHODS.has(method);
		const fields = this.#requestFields(headers);
		const stream = new ClientHttp2Stream(this, settings);
		stream._setSentHeaders(headers);
		if (settings.endStream) stream.end();
		const signal = settings.signal;
		if (signal !== undefined) {
			validateAbortSignal(signal, "options.signal");
			const abort = () => stream.destroy(codedError("ABORT_ERR", "The operation was aborted"));
			if (signal.aborted) abort();
			else {
				signal.addEventListener("abort", abort, { once: true });
				stream.once("close", () => signal.removeEventListener("abort", abort));
			}
		}
		if (this.#connecting) this.#pendingRequests.push(stream);
		else this.#openStream(stream, fields);
		return stream;
	}

	/** Sends a GOAWAY and closes the session once its streams are done. */
	close(callback?: Callback): void {
		if (this.#closed || this.#destroyed) return;
		this.#closed = true;
		if (typeof callback === "function") this.once("close", callback);
		this._sendFrame(encodeGoaway(this.#lastProcessedStreamId(), ERROR_NO_ERROR, Buffer.alloc(0)));
		this.#maybeDestroy();
	}

	/** Destroys the session, failing every open stream with `error`. */
	destroy(error: Dynamic = ERROR_NO_ERROR, code?: number): void {
		if (this.#destroyed) return;
		if (typeof error === "number") {
			code = error;
			error =
				code !== ERROR_NO_ERROR
					? codedError("ERR_HTTP2_SESSION_ERROR", `Session closed with error code ${ERROR_CODE_NAMES[code] ?? code}`)
					: undefined;
		}
		this.#teardown(error);
	}

	/** Sends a PING and reports the round trip to `callback`. */
	ping(payload?: Dynamic, callback?: Callback): boolean {
		if (this.#destroyed) return false;
		const data = payload === undefined ? Buffer.alloc(8) : Buffer.from(payload);
		if (data.length !== 8) {
			throw codedError("ERR_HTTP2_PING_LENGTH", "HTTP2 ping payload must be 8 bytes", RangeError);
		}
		if (typeof callback === "function") this.#pings.set(data.toString("latin1"), callback);
		this._sendFrame(encodePing(data, false));
		return true;
	}

	/** Sends a SETTINGS frame and calls back once the peer acknowledges it. */
	settings(settings: Dynamic, callback?: Callback): void {
		if (this.#destroyed) return;
		const entries: [number, number][] = [];
		for (const id in SETTING_NAMES) {
			const value = settings[SETTING_NAMES[id]];
			if (typeof value === "number") entries.push([Number(id), value]);
			else if (typeof value === "boolean") entries.push([Number(id), value ? 1 : 0]);
		}
		if (typeof callback === "function") this.#settingsCallbacks.push(callback);
		this._sendFrame(encodeSettings(entries, false));
	}

	/** Sets the idle timeout for the whole session. */
	setTimeout(milliseconds: number, callback?: () => void): this {
		if (callback) this.once("timeout", callback);
		clearTimeout(this.#timeout);
		if (milliseconds > 0) {
			this.#timeout = setTimeout(() => {
				if (!this.#destroyed) this.emit("timeout");
			}, milliseconds);
			if (this.#timeout.unref) this.#timeout.unref();
		}
		return this;
	}

	/** Keeps the process alive while the session is open. */
	ref(): void {
		if (this.#socket.ref) this.#socket.ref();
	}

	/** Lets the process exit with the session still open. */
	unref(): void {
		if (this.#socket.unref) this.#socket.unref();
	}

	/** The socket is connected: send the preface and let the queued requests out. */
	#onReady(): void {
		if (this.#destroyed || !this.#connecting) return;
		if (this.#encrypted && this.#socket.alpnProtocol !== "h2") {
			this.#teardown(codedError("ERR_HTTP2_ERROR", `h2 is not supported (ALPN protocol ${String(this.#socket.alpnProtocol)})`));
			return;
		}
		this.#connecting = false;
		this._sendFrame(Buffer.from(CONNECTION_PREFACE, "latin1"));
		this._sendFrame(encodeSettings([], false));
		this.emit("connect", this, this.#socket);
		const pending = this.#pendingRequests;
		this.#pendingRequests = [];
		for (const stream of pending) this.#openStream(stream, this.#requestFields(stream.sentHeaders as OutgoingHeaders));
	}

	/** Validates a request's headers and returns them as HPACK fields, pseudo-headers first. */
	#requestFields(headers: OutgoingHeaders): HeaderPair[] {
		const pseudo: HeaderPair[] = [];
		const regular: HeaderPair[] = [];
		for (const name in headers) {
			const value = headers[name];
			if (value === undefined || name === "") continue;
			const field = name.toLowerCase();
			const values = Array.isArray(value) ? value : [value];
			if (values.length === 0) continue;
			if (SINGLE_VALUE_FIELDS.has(field) && values.length > 1) {
				throw codedError("ERR_HTTP2_HEADER_SINGLE_VALUE", `Header field "${field}" must only have a single value`, TypeError);
			}
			for (const item of values) {
				const text = String(item);
				checkHeader(field, text);
				if (field.startsWith(":")) pseudo.push([field, text]);
				else regular.push([field, text]);
			}
		}
		return [...pseudo, ...regular];
	}

	/** Assigns `stream` an identifier and sends its request headers. */
	#openStream(stream: ClientHttp2Stream, fields: HeaderPair[]): void {
		if (this.#destroyed || this.#closed) {
			stream.destroy(codedError("ERR_HTTP2_GOAWAY_SESSION", "New streams cannot be created after receiving a GOAWAY"));
			return;
		}
		if (this.#nextStreamId > MAX_STREAM_ID) {
			stream.destroy(
				codedError("ERR_HTTP2_OUT_OF_STREAMS", "No stream ID is available because maximum stream ID has been reached"),
			);
			return;
		}
		const id = this.#nextStreamId;
		this.#nextStreamId += 2;
		this.#streams.set(id, stream);
		const requestEnded = stream.writableEnded;
		const sensitive = (stream.sentHeaders as OutgoingHeaders)[sensitiveHeaders];
		const block = encodeHeaderFields(fields, Array.isArray(sensitive) ? sensitive : []);
		// The headers go out before `_assignId`, which flushes a body that was written while
		// the session was still connecting: a DATA frame ahead of its HEADERS is a protocol
		// error the peer answers with GOAWAY ("DATA: stream in idle").
		for (const frame of encodeHeaderBlock(id, block, requestEnded, this._peerMaxFrameSize())) {
			this._sendFrame(frame);
		}
		stream._assignId(id, requestEnded);
	}

	/** Writes a frame to the socket, queueing it while the socket's buffer is full. */
	_sendFrame(frame: Buffer): void {
		if (this.#destroyed) return;
		this.#outbound.push(frame);
		this.#flushOutbound();
	}

	/** Writes queued frames until the socket's buffer fills up, then waits for `drain`. */
	#flushOutbound(): void {
		if (this.#socketBlocked || this.#socket.destroyed) return;
		while (this.#outbound.length > 0) {
			const frame = this.#outbound.shift() as Buffer;
			if (!this.#socket.write(frame)) {
				this.#socketBlocked = true;
				return;
			}
		}
	}

	/** The peer's maximum frame size, used to split outgoing frames. */
	_peerMaxFrameSize(): number {
		const size = this.#remoteSettings.maxFrameSize;
		return typeof size === "number" ? Math.min(size, MAX_FRAME_SIZE) : DEFAULT_MAX_FRAME_SIZE;
	}

	/** The connection's remaining send window. */
	_connectionSendWindow(): number {
		return this.#sendWindow;
	}

	/** Spends `bytes` of the connection's send window. */
	_spendConnectionWindow(bytes: number): void {
		this.#sendWindow -= bytes;
	}

	/** Resets `stream` with `code`. */
	_sendRstStream(stream: ClientHttp2Stream, code: number): void {
		const id = stream.id;
		if (id !== undefined) this._sendFrame(encodeRstStream(id, code));
	}

	/** Sends request trailers, which end the stream. */
	_sendTrailers(stream: ClientHttp2Stream, fields: readonly HeaderPair[]): void {
		const id = stream.id;
		if (id === undefined) return;
		const block = encodeHeaderFields(fields);
		for (const frame of encodeHeaderBlock(id, block, true, this._peerMaxFrameSize())) this._sendFrame(frame);
	}

	/** Removes `stream` from the registry once it is destroyed. */
	_forgetStream(stream: ClientHttp2Stream): void {
		const id = stream.id;
		if (id !== undefined && this.#streams.get(id) === stream) this.#streams.delete(id);
		this.#maybeDestroy();
	}

	/** Gives the peer back the connection and stream window for `bytes` the app consumed. */
	_reportConsumed(id: number | undefined, bytes: number): void {
		if (bytes <= 0 || this.#destroyed) return;
		this.#receiveWindow += bytes;
		this._sendFrame(encodeWindowUpdate(0, bytes));
		if (id !== undefined) this._sendFrame(encodeWindowUpdate(id, bytes));
	}

	/** Feeds socket bytes into the frame parser. */
	#onData(chunk: Buffer): void {
		this.#input = this.#input.length === 0 ? chunk : Buffer.concat([this.#input, chunk]);
		while (this.#input.length >= FRAME_HEADER_SIZE) {
			const header = readFrameHeader(this.#input, 0);
			if (this.#input.length < FRAME_HEADER_SIZE + header.length) break;
			const payload = this.#input.subarray(FRAME_HEADER_SIZE, FRAME_HEADER_SIZE + header.length);
			this.#input = this.#input.subarray(FRAME_HEADER_SIZE + header.length);
			try {
				this.#handleFrame(header, payload);
			} catch (error) {
				this.#protocolFailure(error as Error);
				return;
			}
			if (this.#destroyed) return;
		}
	}

	/** Dispatches one frame; unknown types are ignored (RFC 9113 §4.1). */
	#handleFrame(header: FrameHeader, payload: Buffer): void {
		switch (header.type) {
			case FRAME_DATA:
				this.#onDataFrame(header, payload);
				break;
			case FRAME_HEADERS:
				this.#onHeadersFrame(header, payload);
				break;
			case FRAME_CONTINUATION:
				this.#onContinuationFrame(header, payload);
				break;
			case FRAME_SETTINGS:
				this.#onSettingsFrame(header, payload);
				break;
			case FRAME_PING:
				this.#onPingFrame(header, payload);
				break;
			case FRAME_GOAWAY:
				this.#onGoawayFrame(payload);
				break;
			case FRAME_RST_STREAM: {
				const stream = this.#streams.get(header.streamId);
				if (stream) stream._handleRstStream(decodeRstStream(payload));
				break;
			}
			case FRAME_WINDOW_UPDATE:
				this.#onWindowUpdateFrame(header, payload);
				break;
			case FRAME_PUSH_PROMISE:
				this.#refusePush(header, payload);
				break;
			default:
				break;
		}
	}

	/** A DATA frame: flow-control accounting, then the stream's readable side. */
	#onDataFrame(header: FrameHeader, payload: Buffer): void {
		if (header.streamId === 0) throw protocolError("DATA frame on stream 0");
		this.#receiveWindow -= payload.length;
		if (this.#receiveWindow < 0) {
			throw protocolError("connection flow control window exceeded", ERROR_FLOW_CONTROL_ERROR);
		}
		const stream = this.#streams.get(header.streamId);
		if (!stream) {
			// A refused or already-closed stream: give the window straight back.
			this._reportConsumed(header.streamId, payload.length);
			return;
		}
		stream._handleData(decodeData(header, payload), payload.length);
		if ((header.flags & FLAG_END_STREAM) !== 0) stream._handleEnd();
	}

	/** A HEADERS frame: the start of a header block, or all of a small one. */
	#onHeadersFrame(header: FrameHeader, payload: Buffer): void {
		if (header.streamId === 0) throw protocolError("HEADERS frame on stream 0");
		if (this.#pendingHeader) throw protocolError("HEADERS frame while a header block is incomplete");
		const block = decodeHeaderBlock(header, payload);
		if ((header.flags & FLAG_END_HEADERS) !== 0) this.#deliverHeaderBlock(header.streamId, header.flags, block);
		else this.#pendingHeader = { streamId: header.streamId, flags: header.flags, parts: [block] };
	}

	/** A CONTINUATION frame: more of the header block opened by HEADERS. */
	#onContinuationFrame(header: FrameHeader, payload: Buffer): void {
		const pending = this.#pendingHeader;
		if (!pending) throw protocolError("CONTINUATION frame without a HEADERS frame");
		if (pending.streamId !== header.streamId) throw protocolError("CONTINUATION frame on another stream");
		pending.parts.push(payload);
		if ((header.flags & FLAG_END_HEADERS) === 0) return;
		this.#pendingHeader = undefined;
		this.#deliverHeaderBlock(pending.streamId, pending.flags, Buffer.concat(pending.parts));
	}

	/** Decodes a complete header block and hands it to its stream. */
	#deliverHeaderBlock(streamId: number, flags: number, block: Buffer): void {
		const fields = this.#decoder.decode(block);
		this.#streams.get(streamId)?._handleHeaders(fields, flags);
	}

	/** A SETTINGS frame: apply the peer's values, or settle a callback on an ACK. */
	#onSettingsFrame(header: FrameHeader, payload: Buffer): void {
		if ((header.flags & FLAG_ACK) !== 0) {
			const callback = this.#settingsCallbacks.shift();
			if (callback) callback(null, this.localSettings, 0);
			return;
		}
		const previous = this.#remoteSettings.initialWindowSize;
		for (const [id, value] of decodeSettings(payload)) {
			const name = SETTING_NAMES[id];
			if (name === undefined) continue;
			if (name === "maxFrameSize" && (value < DEFAULT_MAX_FRAME_SIZE || value > MAX_FRAME_SIZE)) {
				throw protocolError(`invalid maximum frame size ${value}`);
			}
			if (name === "initialWindowSize" && value > MAX_WINDOW_SIZE) {
				throw protocolError(`invalid initial window size ${value}`, ERROR_FLOW_CONTROL_ERROR);
			}
			this.#remoteSettings[name] = value;
		}
		this._sendFrame(encodeSettings([], true));
		const delta = this.#remoteSettings.initialWindowSize - previous;
		if (delta !== 0) {
			for (const stream of this.#streams.values()) stream._handleSettingsWindow(delta);
		}
		this.emit("remoteSettings", this.remoteSettings);
	}

	/** A PING frame: acknowledge the peer's, or settle our own. */
	#onPingFrame(header: FrameHeader, payload: Buffer): void {
		if (payload.length !== 8) throw protocolError("PING frame payload is not eight bytes", ERROR_FRAME_SIZE_ERROR);
		if ((header.flags & FLAG_ACK) !== 0) {
			const callback = this.#pings.get(payload.toString("latin1"));
			if (callback) {
				this.#pings.delete(payload.toString("latin1"));
				callback(null, 0, payload);
			}
			return;
		}
		this._sendFrame(encodePing(payload, true));
		this.emit("ping", payload);
	}

	/** A GOAWAY frame: no new streams, and an error code other than zero is fatal. */
	#onGoawayFrame(payload: Buffer): void {
		const { lastStreamId, code, opaque } = decodeGoaway(payload);
		this.emit("goaway", code, lastStreamId, opaque);
		if (code === ERROR_NO_ERROR) {
			this.close();
			return;
		}
		this.#teardown(codedError("ERR_HTTP2_SESSION_ERROR", `Session closed with error code ${ERROR_CODE_NAMES[code] ?? code}`));
	}

	/** A WINDOW_UPDATE frame: the connection's or one stream's send window grows. */
	#onWindowUpdateFrame(header: FrameHeader, payload: Buffer): void {
		const increment = decodeWindowUpdate(payload);
		if (header.streamId === 0) {
			if (increment === 0) throw protocolError("WINDOW_UPDATE increment must not be zero");
			this.#sendWindow += increment;
			for (const stream of this.#streams.values()) stream._handleConnectionWindow();
			return;
		}
		if (increment === 0) throw protocolError("WINDOW_UPDATE increment must not be zero");
		this.#streams.get(header.streamId)?._handleWindowUpdate(increment);
	}

	/** Refuses a server push: this client does not accept pushed streams. */
	#refusePush(header: FrameHeader, payload: Buffer): void {
		let at = 0;
		let end = payload.length;
		if ((header.flags & 8) !== 0) {
			at = 1;
			end -= payload[0];
		}
		if ((header.flags & 32) !== 0) at += 5;
		if (at + 4 > end) throw protocolError("PUSH_PROMISE frame is shorter than its promised stream id", ERROR_FRAME_SIZE_ERROR);
		this._sendFrame(encodeRstStream(payload.readUInt32BE(at) & 0x7fffffff, ERROR_REFUSED_STREAM));
	}

	/** Answers a protocol violation with GOAWAY and destroys the session with `error`. */
	#protocolFailure(error: Error): void {
		if (this.#destroyed) return;
		this._sendFrame(encodeGoaway(0, errorCodeOf(error), Buffer.alloc(0)));
		this.#teardown(error);
	}

	/** The highest stream id still open, for GOAWAY's last-stream-id. */
	#lastProcessedStreamId(): number {
		let last = 0;
		for (const id of this.#streams.keys()) if (id > last) last = id;
		return last;
	}

	/**
	 * The socket is gone: fail the session with whatever error is pending, or with a
	 * "Session closed" error when the peer hung up without a GOAWAY, then emit `close` once.
	 */
	#onSocketClose(): void {
		const error = this.#error ?? (this.#closed ? undefined : codedError("ERR_HTTP2_ERROR", "Session closed"));
		this.#teardown(error);
		if (!this.#closeEmitted) {
			this.#closeEmitted = true;
			this.emit("close");
		}
	}

	/** Fails every open stream, ends the socket and marks the session destroyed. */
	#teardown(error?: Dynamic): void {
		if (this.#destroyed) return;
		this.#destroyed = true;
		this.#closed = true;
		this.#connecting = false;
		if (error != null) {
			this.#error = error;
			this.emit("error", error);
		}
		const streams = [...this.#streams.values()];
		this.#streams.clear();
		for (const stream of streams) stream._handleSessionClose(error);
		for (const stream of this.#pendingRequests) stream._handleSessionClose(error);
		this.#pendingRequests = [];
		this.#outbound = [];
		clearTimeout(this.#timeout);
		this.#timeout = undefined;
		if (!this.#socket.destroyed) this.#socket.end();
		else if (!this.#closeEmitted) {
			this.#closeEmitted = true;
			this.emit("close");
		}
	}

	/** Destroys the session once it is closed and every stream has gone. */
	#maybeDestroy(): void {
		if (this.#destroyed || !this.#closed) return;
		if (this.#streams.size > 0 || this.#pendingRequests.length > 0) return;
		this.#teardown();
	}
}

/** Connects a client session to `authority` (`http:` for h2c, `https:` for h2 over TLS). */
export function connect(authority: Dynamic, options?: Dynamic, listener?: Callback): ClientHttp2Session {
	if (typeof options === "function") {
		listener = options;
		options = undefined;
	}
	const settings = options ?? {};
	const url = typeof authority === "string" ? new URL(authority) : authority;
	if (url === null || typeof url !== "object") throw invalidArgType("authority", ["string", "Object", "URL"], authority);
	const protocol = url.protocol || settings.protocol || "https:";
	const port = url.port !== "" && url.port !== undefined ? String(url.port) : protocol === "http:" ? "80" : "443";
	let host = "localhost";
	if (url.hostname) host = url.hostname.startsWith("[") ? url.hostname.slice(1, -1) : url.hostname;
	else if (url.host) host = url.host;

	let socket: Dynamic;
	if (typeof settings.createConnection === "function") {
		socket = settings.createConnection(url, settings);
	} else if (protocol === "http:") {
		socket = net.connect({ port: Number(port), host, ...settings });
	} else if (protocol === "https:") {
		const tlsOptions = { ...settings, port: Number(port), host };
		if (tlsOptions.servername === undefined && !net.isIP(host)) tlsOptions.servername = host;
		if (!tlsOptions.ALPNCallback) tlsOptions.ALPNProtocols = ["h2"];
		socket = tls.connect(tlsOptions);
	} else {
		throw codedError("ERR_HTTP2_UNSUPPORTED_PROTOCOL", `protocol "${protocol}" is unsupported.`);
	}
	const session = new ClientHttp2Session(settings, socket, protocol, `${settings.servername || host}:${port}`);
	if (typeof listener === "function") session.once("connect", listener);
	return session;
}
