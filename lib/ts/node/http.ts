// node:http — HTTP/1.1 servers and clients (lib/_http_*.js at v26) over node:net.
//
// - Parsing: `internal:net`'s `parseHead` reads a message head natively (request or status
//   line, header fields, llhttp's strictness); the body framing (Content-Length, chunked
//   with extensions and trailers, read-until-close for responses) is the `HTTPParser` state
//   machine below. Heads over `maxHeaderSize` (16 KiB) fail with `HPE_HEADER_OVERFLOW`.
// - `IncomingMessage` is a `Readable`: body chunks are pushed as they arrive and the socket
//   stops reading while the message's buffer is full. `headers` is built from `rawHeaders`
//   on first use, with Node's duplicate rules.
// - `OutgoingMessage` (`ServerResponse`, `ClientRequest`) buffers its output until it has a
//   socket, writes the head with the first body bytes, and frames the body as Node does:
//   `Content-Length` when `end(data)` gives the whole body before anything was written,
//   chunked encoding otherwise (HTTP/1.1, methods with a body), else until close. The
//   socket is corked for the rest of the tick, so a head and its chunks leave in one write.
// - The server answers pipelined requests in order, keeps connections alive for
//   `keepAliveTimeout`, closes idle ones on `close()`, enforces `headersTimeout` and
//   `requestTimeout`, answers malformed requests with 400/431 and emits `'clientError'`,
//   `'checkContinue'`, `'upgrade'` and `'connect'`.
// - `Agent` pools sockets per host:port (`keepAlive`, `maxSockets`, `maxFreeSockets`,
//   `maxTotalSockets`, `scheduling`, `timeout`); `globalAgent` keeps sockets alive for 5 s
//   (Node 19+). A free socket is unreferenced, so it does not keep the program alive.
// Not here: `http.WebSocket`/`CloseEvent`/`MessageEvent`, proxies from the environment
// (`setGlobalProxyFromEnv`), `writeEarlyHints`, `insecureHTTPParser` leniency.

import { HTTP_METHODS } from "internal:http-methods";
import { nextTick, now } from "internal:loop";
import * as native from "internal:net";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import * as net from "node:net";
import { Readable, Stream, finished, getDefaultHighWaterMark } from "node:stream";
import { URL, urlToHttpOptions } from "node:url";
import { codedError, invalidArgType, invalidArgValue } from "internal:errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (err?: Dynamic) => void;

const nop = (): void => {};

export const METHODS: string[] = [...HTTP_METHODS];
const knownMethods: Record<string, true> = Object.create(null);
for (const method of METHODS) knownMethods[method] = true;

export const STATUS_CODES: { [code: number]: string } = {
	100: "Continue", 101: "Switching Protocols", 102: "Processing", 103: "Early Hints",
	200: "OK", 201: "Created", 202: "Accepted", 203: "Non-Authoritative Information", 204: "No Content",
	205: "Reset Content", 206: "Partial Content", 207: "Multi-Status", 208: "Already Reported", 226: "IM Used",
	300: "Multiple Choices", 301: "Moved Permanently", 302: "Found", 303: "See Other", 304: "Not Modified",
	305: "Use Proxy", 307: "Temporary Redirect", 308: "Permanent Redirect",
	400: "Bad Request", 401: "Unauthorized", 402: "Payment Required", 403: "Forbidden", 404: "Not Found",
	405: "Method Not Allowed", 406: "Not Acceptable", 407: "Proxy Authentication Required", 408: "Request Timeout",
	409: "Conflict", 410: "Gone", 411: "Length Required", 412: "Precondition Failed", 413: "Payload Too Large",
	414: "URI Too Long", 415: "Unsupported Media Type", 416: "Range Not Satisfiable", 417: "Expectation Failed",
	418: "I'm a Teapot", 421: "Misdirected Request", 422: "Unprocessable Entity", 423: "Locked",
	424: "Failed Dependency", 425: "Too Early", 426: "Upgrade Required", 428: "Precondition Required",
	429: "Too Many Requests", 431: "Request Header Fields Too Large", 451: "Unavailable For Legal Reasons",
	500: "Internal Server Error", 501: "Not Implemented", 502: "Bad Gateway", 503: "Service Unavailable",
	504: "Gateway Timeout", 505: "HTTP Version Not Supported", 506: "Variant Also Negotiates",
	507: "Insufficient Storage", 508: "Loop Detected", 509: "Bandwidth Limit Exceeded", 510: "Not Extended",
	511: "Network Authentication Required",
};

export const maxHeaderSize = 16384;

const kOutHeaders = Symbol("kOutHeaders");
const kNeedDrain = Symbol("kNeedDrain");
const kCorked = Symbol("corked");
const kHighWaterMark = Symbol("kHighWaterMark");
const kRejectNonStandardBodyWrites = Symbol("kRejectNonStandardBodyWrites");
const kBytesWritten = Symbol("kBytesWritten");
const kHeaders = Symbol("kHeaders");
const kHeadersDistinct = Symbol("kHeadersDistinct");
const kHeadersCount = Symbol("kHeadersCount");
const kTrailers = Symbol("kTrailers");
const kTrailersDistinct = Symbol("kTrailersDistinct");
const kError = Symbol("kError");
const kConnections = Symbol("http.server.connections");
const kConnectionsCheckingInterval = Symbol("http.server.connectionsCheckingInterval");
const kState = Symbol("kState");

// ---------------------------------------------------------------------------------------
// Validation (lib/_http_common.js, lib/_http_outgoing.js).
// ---------------------------------------------------------------------------------------

const checkIsHttpToken = native.isHttpToken;

function checkInvalidHeaderChar(value: Dynamic): boolean {
	if (typeof value === "string") return native.hasInvalidHeaderChar(value);
	const len = value.length;
	for (let i = 0; i < len; i++) {
		const c = value.charCodeAt(i);
		if (c > 255 || (c < 32 && c !== 9) || c === 127) return true;
	}
	return false;
}

function hasInvalidPathChar(value: string): boolean {
	const len = value.length;
	for (let i = 0; i < len; i++) {
		const c = value.charCodeAt(i);
		if (c < 0x21 || c > 0xff) return true;
	}
	return false;
}

export function validateHeaderName(name: unknown, label = "Header name"): void {
	if (typeof name !== "string" || !name || !checkIsHttpToken(name)) {
		throw codedError("ERR_INVALID_HTTP_TOKEN", `${label} must be a valid HTTP token ["${String(name)}"]`, TypeError);
	}
}

export function validateHeaderValue(name: string, value: unknown): void {
	if (value === undefined) throw codedError("ERR_HTTP_INVALID_HEADER_VALUE", `Invalid value "${String(value)}" for header "${name}"`, TypeError);
	if (checkInvalidHeaderChar(String(value))) throw codedError("ERR_INVALID_CHAR", `Invalid character in header content ["${name}"]`, TypeError);
}

const errHeadersSent = (action: string) => codedError("ERR_HTTP_HEADERS_SENT", `Cannot ${action} headers after they are sent to the client`);
const errWriteAfterEnd = () => codedError("ERR_STREAM_WRITE_AFTER_END", "write after end");
const errDestroyed = (name: string) => codedError("ERR_STREAM_DESTROYED", `Cannot call ${name} after a stream was destroyed`);

function connResetException(message: string): Dynamic {
	const ex: Dynamic = new Error(message);
	ex.code = "ECONNRESET";
	return ex;
}

/** The Date header value, recomputed once per second. */
let dateCache = "";
let dateHeaderCache = "";
let dateSecond = -1;
function utcDateHeader(): string {
	const ms = Date.now();
	const second = Math.floor(ms / 1000);
	if (second !== dateSecond) {
		dateSecond = second;
		dateCache = new Date(ms).toUTCString();
		dateHeaderCache = `Date: ${dateCache}\r\n`;
	}
	return dateHeaderCache;
}

// ---------------------------------------------------------------------------------------
// HTTPParser: message heads from `parseHead`, body framing here.
// ---------------------------------------------------------------------------------------

const HEAD = 0;
const BODY_LENGTH = 1;
const CHUNK_SIZE = 2;
const CHUNK_DATA = 3;
const CHUNK_END = 4;
const TRAILERS = 5;
const BODY_EOF = 6;
const DEAD = 7;

/** What `onHeadersComplete` asks for. */
const BODY = 0;
const SKIP_BODY = 1;
const UPGRADE = 2;

const headErrors: [string, string][] = [
	["HPE_INTERNAL", "Internal error"],
	["HPE_INVALID_METHOD", "Invalid method encountered"],
	["HPE_INVALID_URL", "Invalid characters in url"],
	["HPE_INVALID_VERSION", "Invalid HTTP version"],
	["HPE_INVALID_STATUS", "Invalid status code"],
	["HPE_INVALID_HEADER_TOKEN", "Invalid header field char"],
	["HPE_INVALID_HEADER_TOKEN", "Invalid header value char"],
	["HPE_HEADER_OVERFLOW", "Header overflow"],
	["HPE_CR_EXPECTED", "Missing expected CR after header value"],
	["HPE_INVALID_CONTENT_LENGTH", "Invalid character in Content-Length"],
	["HPE_UNEXPECTED_CONTENT_LENGTH", "Duplicate Content-Length"],
	["HPE_UNEXPECTED_CONTENT_LENGTH", "Transfer-Encoding can't be present with Content-Length"],
	["HPE_INVALID_TRANSFER_ENCODING", "Request has invalid `Transfer-Encoding`"],
];

function parseError(code: string, reason: string): Dynamic {
	const err: Dynamic = new Error(`Parse Error: ${reason}`);
	err.code = code;
	err.reason = reason;
	return err;
}

/** A message head, as `onHeadersComplete` receives it. */
interface Head {
	versionMajor: number;
	versionMinor: number;
	method: string | null;
	url: string;
	statusCode: number;
	statusMessage: string;
	rawHeaders: string[];
	/** How many `rawHeaders` entries `headers` exposes (the parser's `maxHeaderPairs`). */
	headersCount: number;
	upgrade: boolean;
	shouldKeepAlive: boolean;
	hasHost: boolean;
	expect: boolean;
}

interface ParserHooks {
	/** The first byte of a message arrived. */
	onMessageBegin?(): void;
	onHeadersComplete(head: Head): number;
	onBody(chunk: Buffer): void;
	onMessageComplete(rawTrailers: string[]): void;
	onUpgrade?(rest: Buffer): void;
}

export class HTTPParser {
	static REQUEST = 1;
	static RESPONSE = 2;
	readonly response: boolean;
	maxHeaderSize: number;
	hooks: ParserHooks;
	state = HEAD;
	remaining = 0;
	pending: Buffer | null = null;
	trailers: string[] = [];
	/** The message being read keeps the connection open afterwards. */
	shouldKeepAlive = true;
	/** The head asked for a protocol switch: the rest of the bytes are not HTTP. */
	upgraded = false;
	/** The bytes after an upgrading head. */
	upgradeHead: Buffer | undefined = undefined;
	/** Bytes of the current head and body read so far (for `bytesParsed`). */
	incoming: Dynamic = null;
	socket: Dynamic = null;
	outgoing: Dynamic = null;
	maxHeaderPairs = 2000;
	/** A message has begun and not completed yet. */
	_inMessage = false;

	constructor(kind: number, maxSize: number, hooks: ParserHooks) {
		this.response = kind === HTTPParser.RESPONSE;
		this.maxHeaderSize = maxSize;
		this.hooks = hooks;
	}

	reinitialize(kind: number, maxSize: number, hooks: ParserHooks): void {
		(this as Dynamic).response = kind === HTTPParser.RESPONSE;
		this.maxHeaderSize = maxSize;
		this.hooks = hooks;
		this.state = HEAD;
		this.remaining = 0;
		this.pending = null;
		this.trailers = [];
		this.shouldKeepAlive = true;
		this.upgraded = false;
		this.upgradeHead = undefined;
		this.incoming = null;
		this.socket = null;
		this.outgoing = null;
		this.maxHeaderPairs = 2000;
		this._inMessage = false;
	}

	/** Parses `chunk`; an Error for malformed input. */
	execute(chunk: Buffer): Dynamic {
		let data = chunk;
		if (this.pending !== null) {
			data = Buffer.concat([this.pending, chunk]);
			this.pending = null;
		}
		const length = data.length;
		let at = 0;
		while (at < length) {
			switch (this.state) {
				case HEAD: {
					if (!this._inMessage) {
						// Blank lines between messages are not part of one.
						while (at < length && (data[at] === 13 || data[at] === 10)) at++;
						if (at === length) break;
						this._inMessage = true;
						if (this.hooks.onMessageBegin) this.hooks.onMessageBegin();
					}
					const head = native.parseHead(data, at, length, this.response, this.maxHeaderSize);
					if (head === 0) {
						this.pending = data.subarray(at);
						return undefined;
					}
					if (typeof head === "number") {
						const [code, reason] = headErrors[-head] ?? headErrors[0];
						this.state = DEAD;
						return parseError(code, reason);
					}
					at = head[0];
					const error = parserHeadersComplete(this, head);
					if (error !== undefined) {
						this.state = DEAD;
						return error;
					}
					if (this.upgraded) {
						if (this.hooks.onUpgrade) this.hooks.onUpgrade(data.subarray(at));
						return undefined;
					}
					break;
				}
				case BODY_LENGTH: {
					const take = Math.min(this.remaining, length - at);
					const piece = data.subarray(at, at + take);
					at += take;
					this.remaining -= take;
					this.hooks.onBody(piece);
					if (this.remaining === 0) parserComplete(this);
					break;
				}
				case CHUNK_SIZE: {
					let lf = -1;
					for (let i = at; i < length; i++) {
						if (data[i] === 10) {
							lf = i;
							break;
						}
					}
					if (lf === -1) {
						if (length - at > 4096) return parserFail(this, "HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
						this.pending = data.subarray(at);
						return undefined;
					}
					let size = 0;
					let digits = 0;
					let i = at;
					for (; i < lf; i++) {
						const c = data[i];
						let v: number;
						if (c >= 48 && c <= 57) v = c - 48;
						else if (c >= 97 && c <= 102) v = c - 87;
						else if (c >= 65 && c <= 70) v = c - 55;
						else break;
						size = size * 16 + v;
						digits++;
						if (size > Number.MAX_SAFE_INTEGER) return parserFail(this, "HPE_INVALID_CHUNK_SIZE", "Chunk size overflow");
					}
					if (digits === 0) return parserFail(this, "HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
					// The rest of the line: optional whitespace and `;extensions`, then CR.
					let end = lf;
					if (end > i && data[end - 1] === 13) end--;
					while (i < end && (data[i] === 32 || data[i] === 9)) i++;
					if (i < end && data[i] !== 59) return parserFail(this, "HPE_INVALID_CHUNK_SIZE", "Invalid character in chunk size");
					for (let j = i; j < end; j++) {
						if (data[j] === 13) return parserFail(this, "HPE_STRICT", "Expected LF after chunk size");
					}
					at = lf + 1;
					if (size === 0) {
						this.state = TRAILERS;
						if (this.trailers.length) this.trailers = [];
					} else {
						this.state = CHUNK_DATA;
						this.remaining = size;
					}
					break;
				}
				case CHUNK_DATA: {
					const take = Math.min(this.remaining, length - at);
					const piece = data.subarray(at, at + take);
					at += take;
					this.remaining -= take;
					this.hooks.onBody(piece);
					if (this.remaining === 0) this.state = CHUNK_END;
					break;
				}
				case CHUNK_END: {
					if (data[at] === 13) {
						if (at + 1 >= length) {
							this.pending = data.subarray(at);
							return undefined;
						}
						if (data[at + 1] !== 10) return parserFail(this, "HPE_STRICT", "Expected LF after chunk data");
						at += 2;
					} else if (data[at] === 10) {
						at += 1;
					} else {
						return parserFail(this, "HPE_STRICT", "Expected LF after chunk data");
					}
					this.state = CHUNK_SIZE;
					break;
				}
				case TRAILERS: {
					let lf = -1;
					for (let i = at; i < length; i++) {
						if (data[i] === 10) {
							lf = i;
							break;
						}
					}
					if (lf === -1) {
						if (length - at > this.maxHeaderSize) return parserFail(this, "HPE_HEADER_OVERFLOW", "Header overflow");
						this.pending = data.subarray(at);
						return undefined;
					}
					let end = lf;
					if (end > at && data[end - 1] === 13) end--;
					if (end === at) {
						at = lf + 1;
						parserComplete(this);
						break;
					}
					const line = data.toString("latin1", at, end);
					const colon = line.indexOf(":");
					if (colon <= 0 || !checkIsHttpToken(line.slice(0, colon))) return parserFail(this, "HPE_INVALID_HEADER_TOKEN", "Invalid header field char");
					this.trailers.push(line.slice(0, colon), line.slice(colon + 1).trim());
					at = lf + 1;
					break;
				}
				case BODY_EOF: {
					const piece = data.subarray(at);
					at = length;
					this.hooks.onBody(piece);
					break;
				}
				default:
					return undefined;
			}
		}
		return undefined;
	}

	/** The peer closed: completes a message read until close; an Error for a truncated one. */
	finish(): Dynamic {
		const state = this.state;
		if (state === BODY_EOF) {
			parserComplete(this);
			this.state = DEAD;
			return undefined;
		}
		this.state = DEAD;
		if (state === HEAD) {
			if (this.pending !== null && this.pending.length > 0) {
				this.pending = null;
				return parseError("HPE_INVALID_EOF_STATE", "Invalid EOF state");
			}
			return undefined;
		}
		if (state === DEAD) return undefined;
		return parseError("HPE_INVALID_EOF_STATE", "Invalid EOF state");
	}

	close(): void {
		this.state = DEAD;
		this.pending = null;
	}
}

const emptyTrailers: string[] = [];

function parserFail(parser: HTTPParser, code: string, reason: string): Dynamic {
	parser.state = DEAD;
	return parseError(code, reason);
}

function parserComplete(parser: HTTPParser): void {
	parser.state = parser.shouldKeepAlive || !parser.response ? HEAD : DEAD;
	parser._inMessage = false;
	const trailers = parser.trailers.length ? parser.trailers : emptyTrailers;
	if (parser.trailers.length) parser.trailers = [];
	parser.hooks.onMessageComplete(trailers);
}

function parserHeadersComplete(parser: HTTPParser, parsed: Dynamic[]): Dynamic {
	const versionMajor = parsed[1];
	const versionMinor = parsed[2];
	const response = parser.response;
	const raw: string[] = parsed[5];
	const flags: number = parsed[6];
	const contentLength: number = parsed[7];
	let method: string | null = null;
	if (!response) {
		method = parsed[3];
		if (knownMethods[method as string] !== true) return parseError("HPE_INVALID_METHOD", "Invalid method encountered");
	}
	const status: number = response ? parsed[3] : 0;
	// See `Framing::finish` in `net_native.rs`.
	const chunked = (flags & 1) !== 0;
	const shouldKeepAlive = (flags & 2) !== 0;
	const bodiless = (flags & 32) !== 0;
	parser.shouldKeepAlive = shouldKeepAlive;
	const action = parser.hooks.onHeadersComplete({
		versionMajor,
		versionMinor,
		method,
		url: response ? "" : parsed[4],
		statusCode: status,
		statusMessage: response ? parsed[4] : "",
		rawHeaders: raw,
		headersCount: Math.min(raw.length, parser.maxHeaderPairs),
		upgrade: (flags & 4) !== 0 || method === "CONNECT",
		shouldKeepAlive,
		hasHost: (flags & 8) !== 0,
		expect: (flags & 16) !== 0,
	});
	if (action === UPGRADE) {
		parser.state = DEAD;
		parser.upgraded = true;
		return undefined;
	}
	if (action === SKIP_BODY || bodiless) {
		if (response && status >= 100 && status < 200 && status !== 101) {
			// An interim response: the final one follows on the same connection.
			parser.state = HEAD;
			parser._inMessage = false;
			return undefined;
		}
		parserComplete(parser);
		return undefined;
	}
	if (chunked) {
		parser.state = CHUNK_SIZE;
	} else if (contentLength > 0) {
		parser.state = BODY_LENGTH;
		parser.remaining = contentLength;
	} else if (contentLength === 0 || !response) {
		parserComplete(parser);
	} else {
		parser.state = BODY_EOF;
	}
	return undefined;
}

// ---------------------------------------------------------------------------------------
// IncomingMessage (lib/_http_incoming.js).
// ---------------------------------------------------------------------------------------

/** Header fields whose duplicates are dropped (Node's `matchKnownFields`). */
const singleValueHeaders: Record<string, true> = {
	"content-type": true, "content-length": true, "user-agent": true, referer: true, host: true, authorization: true,
	"proxy-authorization": true, "if-modified-since": true, "if-unmodified-since": true, from: true, location: true,
	"max-forwards": true, "retry-after": true, etag: true, "last-modified": true, server: true, age: true, expires: true,
};

function lowerHeaderName(field: string): string {
	// Read the current raw name: users can edit rawHeaders before the lazy getter runs.
	return native.lowerHttpHeader(field) ?? field.toLowerCase();
}

function addHeaderLine(field: string, value: string, dest: Dynamic, joinDuplicates: boolean): void {
	const key = lowerHeaderName(field);
	const existing = dest[key];
	if (existing === undefined) {
		dest[key] = key === "set-cookie" ? [value] : value;
		return;
	}
	if (key === "set-cookie") existing.push(value);
	else if (joinDuplicates) dest[key] = `${existing}, ${value}`;
	else if (singleValueHeaders[key] === true) return;
	else if (key === "cookie") dest[key] = `${existing}; ${value}`;
	else dest[key] = `${existing}, ${value}`;
}

/** The first `count` entries of `raw` as `headersDistinct`/`trailersDistinct`. */
function distinctHeaders(raw: string[], count: number): Dynamic {
	const out: Dynamic = {};
	for (let i = 0; i < count; i += 2) {
		const key = lowerHeaderName(raw[i]);
		if (out[key] === undefined) out[key] = [raw[i + 1]];
		else out[key].push(raw[i + 1]);
	}
	return out;
}

function readStart(socket: Dynamic): void {
	if (socket && !socket._paused && socket.readable) socket.resume();
}

function readStop(socket: Dynamic): void {
	if (socket) socket.pause();
}

export class IncomingMessage extends Readable {
	socket: Dynamic;
	httpVersionMajor: number | null = null;
	httpVersionMinor: number | null = null;
	httpVersion: string | null = null;
	complete = false;
	rawHeaders: string[] = [];
	rawTrailers: string[] = [];
	joinDuplicateHeaders = false;
	aborted = false;
	upgrade: boolean | null = null;
	url = "";
	method: string | null = null;
	statusCode: number | null = null;
	statusMessage: string | null = null;
	client: Dynamic;
	req: Dynamic = null;
	_consuming = false;
	_dumped = false;
	[kHeaders]: Dynamic = null;
	[kHeadersDistinct]: Dynamic = null;
	/** How many `rawHeaders` entries `headers` and `headersDistinct` read (the head's `maxHeaderPairs` cap). */
	[kHeadersCount] = 0;
	[kTrailers]: Dynamic = null;
	[kTrailersDistinct]: Dynamic = null;

	constructor(socket: Dynamic) {
		const hwm = socket?.readableHighWaterMark;
		super(hwm !== undefined && hwm !== getDefaultHighWaterMark(false) ? { highWaterMark: hwm } : undefined);
		this._readableState.readingMore = true;
		this.socket = socket;
		this.client = socket;
	}

	get connection(): Dynamic {
		return this.socket;
	}

	set connection(value: Dynamic) {
		this.socket = value;
	}

	get headers(): Dynamic {
		if (this[kHeaders] === null) {
			const dest: Dynamic = {};
			const raw = this.rawHeaders;
			for (let i = 0; i < this[kHeadersCount]; i += 2) addHeaderLine(raw[i], raw[i + 1], dest, this.joinDuplicateHeaders);
			this[kHeaders] = dest;
		}
		return this[kHeaders];
	}

	set headers(value: Dynamic) {
		this[kHeaders] = value;
	}

	get headersDistinct(): Dynamic {
		if (this[kHeadersDistinct] === null) this[kHeadersDistinct] = distinctHeaders(this.rawHeaders, this[kHeadersCount]);
		return this[kHeadersDistinct];
	}

	set headersDistinct(value: Dynamic) {
		this[kHeadersDistinct] = value;
	}

	get trailers(): Dynamic {
		if (this[kTrailers] === null) {
			const dest: Dynamic = {};
			const raw = this.rawTrailers;
			for (let i = 0; i < raw.length; i += 2) addHeaderLine(raw[i], raw[i + 1], dest, this.joinDuplicateHeaders);
			this[kTrailers] = dest;
		}
		return this[kTrailers];
	}

	set trailers(value: Dynamic) {
		this[kTrailers] = value;
	}

	get trailersDistinct(): Dynamic {
		if (this[kTrailersDistinct] === null) this[kTrailersDistinct] = distinctHeaders(this.rawTrailers, this.rawTrailers.length);
		return this[kTrailersDistinct];
	}

	set trailersDistinct(value: Dynamic) {
		this[kTrailersDistinct] = value;
	}

	setTimeout(msecs: number, callback?: () => void): this {
		if (callback) this.on("timeout", callback);
		this.socket.setTimeout(msecs);
		return this;
	}

	_onFastResume(): boolean {
		if (this._read !== IncomingMessage.prototype._read || this.resume !== Readable.prototype.resume) return false;
		if (this._readableState.reading) return false;
		if (!this._consuming) {
			this._readableState.readingMore = false;
			this._consuming = true;
		}
		if (this.socket?.readable && !this.socket._paused && !this.socket._readableState.flowing) {
			readStart(this.socket);
		}
		return true;
	}

	_read(_n: number): void {
		if (!this._consuming) {
			this._readableState.readingMore = false;
			this._consuming = true;
		}
		if (this.socket?.readable) readStart(this.socket);
	}

	_destroy(error: Dynamic, cb: Callback): void {
		if (!this.readableEnded || !this.complete) {
			this.aborted = true;
			this.emit("aborted");
		}
		if (this.socket && !this.socket.destroyed && this.aborted) {
			this.socket.destroy(error);
			const cleanup = finished(this.socket, (e: Dynamic) => {
				if (e?.code === "ERR_STREAM_PREMATURE_CLOSE") e = null;
				cleanup();
				nextTick(onIncomingError, this, e || error, cb);
			});
		} else {
			nextTick(onIncomingError, this, error, cb);
		}
	}

	_addHeaderLines(headers: string[], n: number): void {
		if (headers?.length) {
			const dest = this.complete ? this.trailers : this.headers;
			for (let i = 0; i < n; i += 2) addHeaderLine(headers[i], headers[i + 1], dest, this.joinDuplicateHeaders);
		}
	}

	_addHeaderLine(field: string, value: string, dest: Dynamic): void {
		addHeaderLine(field, value, dest, this.joinDuplicateHeaders);
	}

	_dump(): void {
		if (!this._dumped) {
			this._dumped = true;
			const rs = this._readableState;
			if (
				this.complete &&
				rs.ended &&
				rs.length === 0 &&
				!rs.readableListening &&
				this.listenerCount("end") === 0 &&
				this.listenerCount("close") === 0 &&
				this.listenerCount("resume") === 0 &&
				this.listenerCount("readable") === 0 &&
				this._destroy === IncomingMessage.prototype._destroy
			) {
				this.removeAllListeners("data");
				rs.flowing = true;
				rs.endEmitted = true;
				rs.destroyed = true;
				rs.closed = true;
				rs.closeEmitted = true;
				return;
			}
			this.removeAllListeners("data");
			this.resume();
		}
	}
}

(IncomingMessage.prototype as Dynamic)._fastDataResume = true;
const readablePush = Readable.prototype.push;

function deliverIncomingBody(incoming: IncomingMessage, chunk: Buffer, sock: Dynamic): void {
	const rs = incoming._readableState;
	if (
		chunk.length > 0 &&
		rs.flowing === true &&
		rs.length === 0 &&
		rs.decoder === null &&
		!rs.objectMode &&
		!rs.destroyed &&
		!rs.errored &&
		!rs.ended &&
		incoming.push === readablePush
	) {
		rs.reading = false;
		rs.dataEmitted = true;
		if (rs.multiAwaitDrain) rs.awaitDrainWriters.clear();
		else rs.awaitDrainWriters = null;
		if (incoming.listenerCount("data") > 0) incoming.emit("data", chunk);
		return;
	}
	if (!incoming.push(chunk)) readStop(sock);
}

function deliverIncomingComplete(incoming: IncomingMessage, trailers: string[]): void {
	incoming.complete = true;
	if (trailers.length) incoming.rawTrailers = trailers;
	const rs = incoming._readableState;
	if (
		rs.length === 0 &&
		rs.decoder === null &&
		!rs.objectMode &&
		!rs.destroyed &&
		!rs.errored &&
		!rs.ended &&
		!rs.endEmitted &&
		!rs.endScheduled &&
		incoming.push === readablePush
	) {
		if (rs.flowing === true) {
			rs.reading = false;
			rs.ended = true;
			rs.endEmitted = true;
			incoming.emit("end");
			if (rs.autoDestroy && !rs.destroyed) {
				if (
					incoming.listenerCount("close") === 0 &&
					incoming.listenerCount("error") === 0 &&
					incoming._destroy === IncomingMessage.prototype._destroy
				) {
					rs.destroyed = true;
					rs.closed = true;
					rs.closeEmitted = true;
				} else {
					incoming.destroy();
				}
			}
			return;
		}
		if (!rs.readableListening && incoming.listenerCount("readable") === 0) {
			rs.reading = false;
			rs.ended = true;
			rs.needReadable = false;
			return;
		}
	}
	incoming.push(null);
}

function onIncomingError(self: IncomingMessage, error: Dynamic, cb: Callback): void {
	if (self.listenerCount("error") === 0) cb();
	else cb(error);
}

// ---------------------------------------------------------------------------------------
// OutgoingMessage (lib/_http_outgoing.js).
// ---------------------------------------------------------------------------------------

interface Output {
	data: Dynamic;
	encoding: Dynamic;
	callback: Callback | null;
}

interface HeaderState {
	connection: boolean;
	contLen: boolean;
	te: boolean;
	date: boolean;
	expect: boolean;
	trailer: boolean;
	header: string;
}

const sharedHeaderState: HeaderState = {
	connection: false,
	contLen: false,
	te: false,
	date: false,
	expect: false,
	trailer: false,
	header: "",
};
let sharedHeaderStateInUse = false;

function isCookieField(name: string): boolean {
	return name.length === 6 && name.toLowerCase() === "cookie";
}

function matchHeader(self: OutgoingMessage, state: HeaderState, field: string, value: Dynamic): void {
	if (field.length < 4 || field.length > 17) return;
	const key = lowerHeaderName(field);
	switch (key) {
		case "connection":
			state.connection = true;
			self._removedConnection = false;
			if (/(?:^|\W)close(?:$|\W)/i.test(String(value))) self._last = true;
			else self.shouldKeepAlive = true;
			break;
		case "transfer-encoding":
			state.te = true;
			self._removedTE = false;
			if (/(?:^|\W)chunked(?:$|\W)/i.test(String(value))) self.chunkedEncoding = true;
			break;
		case "content-length":
			state.contLen = true;
			self._contentLength = +value;
			self._removedContLen = false;
			break;
		case "date":
		case "expect":
		case "trailer":
			state[key] = true;
			break;
		case "keep-alive":
			self._defaultKeepAlive = false;
			break;
	}
}

function storeHeader(self: OutgoingMessage, state: HeaderState, key: string, value: Dynamic, validate: boolean): void {
	if (validate) validateHeaderValue(key, value);
	state.header += `${key}: ${value}\r\n`;
	matchHeader(self, state, key, value);
}

function processHeader(self: OutgoingMessage, state: HeaderState, key: string, value: Dynamic, validate: boolean): void {
	if (validate) validateHeaderName(key);
	if (Array.isArray(value)) {
		if (value.length < 2 || !isCookieField(key)) {
			for (let i = 0; i < value.length; i++) storeHeader(self, state, key, value[i], validate);
			return;
		}
		value = value.join("; ");
	}
	storeHeader(self, state, key, value, validate);
}

function connectionCorkNT(conn: Dynamic): void {
	conn.uncork();
}

function onOutgoingError(msg: OutgoingMessage, err: Dynamic, callback: Callback): void {
	nextTick(() => {
		callback(err);
		if (!msg.destroyed) msg.emit("error", err);
	});
}

function writeChunk(msg: OutgoingMessage, chunk: Dynamic, encoding: Dynamic, callback: Dynamic, fromEnd: boolean): boolean {
	if (typeof callback !== "function") callback = nop;
	if (chunk === null) throw codedError("ERR_STREAM_NULL_VALUES", "May not write null values to stream", TypeError);
	if (typeof chunk !== "string" && !(chunk instanceof Uint8Array)) throw invalidArgType("chunk", ["string", "Buffer", "Uint8Array"], chunk);
	let err: Dynamic;
	if (msg.finished) err = errWriteAfterEnd();
	else if (msg.destroyed) err = errDestroyed("write");
	if (err) {
		if (!msg.destroyed) onOutgoingError(msg, err, callback);
		else nextTick(callback, err);
		return false;
	}
	let len: number | undefined;
	if (msg.strictContentLength) {
		len = typeof chunk === "string" ? Buffer.byteLength(chunk, encoding) : chunk.byteLength;
		if (typeof msg._contentLength === "number" && !msg.chunkedEncoding) {
			const total = msg[kBytesWritten] + len;
			if (fromEnd ? total !== msg._contentLength : total > msg._contentLength) {
				throw codedError("ERR_HTTP_CONTENT_LENGTH_MISMATCH", `Response body's content-length of ${total} byte(s) does not match the content-length of ${msg._contentLength} byte(s) set in header`);
			}
		}
		msg[kBytesWritten] += len;
	}
	if (!msg._header) {
		if (fromEnd) {
			len ??= typeof chunk === "string" ? Buffer.byteLength(chunk, encoding) : chunk.byteLength;
			msg._contentLength = len;
		}
		msg._implicitHeader();
	}
	if (!msg._hasBody) {
		if (msg[kRejectNonStandardBodyWrites]) throw codedError("ERR_HTTP_BODY_NOT_ALLOWED", "Adding content for this request method or response status is not allowed.");
		nextTick(callback);
		return true;
	}
	const socket = msg.socket;
	if (!fromEnd && socket && !socket.writableCorked) {
		socket.cork();
		nextTick(connectionCorkNT, socket);
	}
	if (msg.chunkedEncoding && chunk.length !== 0) {
		len ??= typeof chunk === "string" ? Buffer.byteLength(chunk, encoding) : chunk.byteLength;
		const sizeLine = `${len.toString(16)}\r\n`;
		if (typeof chunk === "string" && (encoding === "utf8" || encoding === "latin1" || !encoding)) {
			return msg._send(`${sizeLine}${chunk}\r\n`, encoding, callback);
		}
		const body = typeof chunk === "string" ? Buffer.from(chunk, encoding) : chunk;
		return msg._send(Buffer.concat([Buffer.from(sizeLine, "latin1"), body, crlfBuf]), null, callback);
	}
	return msg._send(chunk, encoding, callback, len);
}

function wireStringEncoding(encoding: Dynamic, socket: Dynamic): boolean {
	return encoding === "utf8" || encoding === "latin1" ||
		(!encoding && socket._writableState.defaultEncoding === "utf8");
}

// Keep custom socket implementations and their write/cork hooks on the ordinary path.
const netSocketWrite = net.Socket.prototype.write;
const netSocketWriteOne = net.Socket.prototype._write;
const netSocketWriteMany = net.Socket.prototype._writev;
const netSocketCork = net.Socket.prototype.cork;
const netSocketUncork = net.Socket.prototype.uncork;

function canCombineSocketWrites(socket: Dynamic): boolean {
	return socket.write === netSocketWrite && socket._write === netSocketWriteOne &&
		socket._writev === netSocketWriteMany && socket.cork === netSocketCork &&
		socket.uncork === netSocketUncork;
}

const crlfBuf = Buffer.from("\r\n");
const finalChunkBuf = Buffer.from("\r\n0\r\n\r\n");

function onFinish(outmsg: OutgoingMessage): void {
	if (outmsg?.socket?._hadError) return;
	outmsg.emit("finish");
}

export class OutgoingMessage extends Stream {
	outputData: Output[] = [];
	outputSize = 0;
	writable = true;
	destroyed = false;
	_last = false;
	chunkedEncoding = false;
	shouldKeepAlive = true;
	maxRequestsOnConnectionReached = false;
	_defaultKeepAlive = true;
	useChunkedEncodingByDefault = true;
	sendDate = false;
	_removedConnection = false;
	_removedContLen = false;
	_removedTE = false;
	strictContentLength = false;
	_contentLength: number | null = null;
	_hasBody = true;
	_trailer = "";
	finished = false;
	_headerSent = false;
	_closed = false;
	socket: Dynamic = null;
	_header: string | null = null;
	_keepAliveTimeout = 0;
	_maxRequestsPerSocket = 0;
	_onPendingData: (delta: number) => void = nop;
	agent: Dynamic = undefined;
	[kOutHeaders]: Dynamic = null;
	[kNeedDrain] = false;
	[kCorked] = 0;
	[kBytesWritten] = 0;
	[kHighWaterMark]: number;
	[kRejectNonStandardBodyWrites]: boolean;
	[kError]: Dynamic = undefined;

	constructor(options?: Dynamic) {
		super();
		this[kHighWaterMark] = options?.highWaterMark ?? getDefaultHighWaterMark(false);
		this[kRejectNonStandardBodyWrites] = options?.rejectNonStandardBodyWrites ?? false;
	}

	get writableFinished(): boolean {
		return this.finished && this.outputSize === 0 && (!this.socket || this.socket.writableLength === 0);
	}

	get writableObjectMode(): boolean {
		return false;
	}

	get writableLength(): number {
		return this.outputSize + (this.socket ? this.socket.writableLength : 0);
	}

	get writableHighWaterMark(): number {
		return this.socket ? this.socket.writableHighWaterMark : this[kHighWaterMark];
	}

	get writableCorked(): number {
		return this[kCorked];
	}

	get writableEnded(): boolean {
		return this.finished;
	}

	get writableNeedDrain(): boolean {
		return !this.destroyed && !this.finished && this[kNeedDrain];
	}

	get connection(): Dynamic {
		return this.socket;
	}

	set connection(value: Dynamic) {
		this.socket = value;
	}

	get headersSent(): boolean {
		return !!this._header;
	}

	get closed(): boolean {
		return this._closed;
	}

	get errored(): Dynamic {
		return this[kError] ?? null;
	}

	cork(): void {
		this[kCorked]++;
		if (this.socket) this.socket.cork();
	}

	uncork(): void {
		if (this[kCorked]) this[kCorked]--;
		if (this.socket) this.socket.uncork();
	}

	setTimeout(msecs: number, callback?: () => void): this {
		if (callback) this.on("timeout", callback);
		if (!this.socket) {
			this.once("socket", (socket: Dynamic) => socket.setTimeout(msecs));
		} else {
			this.socket.setTimeout(msecs);
		}
		return this;
	}

	destroy(error?: Dynamic): this {
		if (this.destroyed) return this;
		this.destroyed = true;
		this[kError] = error;
		if (this.socket) this.socket.destroy(error);
		else this.once("socket", (socket: Dynamic) => socket.destroy(error));
		return this;
	}

	_send(data: Dynamic, encoding: Dynamic, callback: Callback | null, byteLength?: number): boolean {
		if (!this._headerSent && this._header !== null) {
			if (typeof data === "string" && (encoding === "utf8" || encoding === "latin1" || !encoding)) {
				data = this._header + data;
			} else {
				const header = this._header;
				this.outputData.unshift({ data: header, encoding: "latin1", callback: null });
				this.outputSize += header.length;
				this._onPendingData(header.length);
			}
			this._headerSent = true;
		}
		return this._writeRaw(data, encoding, callback, byteLength);
	}

	_writeRaw(data: Dynamic, encoding: Dynamic, callback: Callback | null, _size?: number): boolean {
		const conn = this.socket;
		if (conn?.destroyed) return false;
		if (typeof encoding === "function") {
			callback = encoding;
			encoding = null;
		}
		if (conn && conn._httpMessage === this && conn.writable) {
			if (this.outputData.length) this._flushOutput(conn);
			return conn.write(data, encoding, callback);
		}
		this.outputData.push({ data, encoding, callback });
		this.outputSize += data.length;
		this._onPendingData(data.length);
		return this.outputSize < this[kHighWaterMark];
	}

	_storeHeader(firstLine: string, headers: Dynamic): void {
		let header = firstLine;
		let hasConnection = false;
		let hasContLen = false;
		let hasTE = false;
		let hasDate = false;
		let hasExpect = false;
		let hasTrailer = false;
		if (headers) {
			const useShared = !sharedHeaderStateInUse;
			const state: HeaderState = useShared
				? sharedHeaderState
				: { connection: false, contLen: false, te: false, date: false, expect: false, trailer: false, header: firstLine };
			if (useShared) {
				sharedHeaderStateInUse = true;
				state.connection = false;
				state.contLen = false;
				state.te = false;
				state.date = false;
				state.expect = false;
				state.trailer = false;
				state.header = firstLine;
			}
			try {
				if (headers === this[kOutHeaders]) {
					for (const key in headers) {
						const entry = headers[key];
						processHeader(this, state, entry[0], entry[1], false);
					}
				} else if (Array.isArray(headers)) {
					if (headers.length && Array.isArray(headers[0])) {
						for (let i = 0; i < headers.length; i++) processHeader(this, state, headers[i][0], headers[i][1], true);
					} else {
						if (headers.length % 2 !== 0) throw invalidArgValue("headers", headers);
						for (let n = 0; n < headers.length; n += 2) processHeader(this, state, headers[n], headers[n + 1], true);
					}
				} else {
					for (const key in headers) {
						if (Object.hasOwn(headers, key)) processHeader(this, state, key, headers[key], true);
					}
				}
				header = state.header;
				hasConnection = state.connection;
				hasContLen = state.contLen;
				hasTE = state.te;
				hasDate = state.date;
				hasExpect = state.expect;
				hasTrailer = state.trailer;
			} finally {
				if (useShared) {
					state.header = "";
					sharedHeaderStateInUse = false;
				}
			}
		}
		if (this.sendDate && !hasDate) header += utcDateHeader();
		const statusCode = (this as Dynamic).statusCode;
		if (this.chunkedEncoding && (statusCode === 204 || statusCode === 304)) {
			this.chunkedEncoding = false;
			this.shouldKeepAlive = false;
		}
		if (this._removedConnection) {
			this._last = !this.shouldKeepAlive;
		} else if (!hasConnection) {
			const shouldSendKeepAlive = this.shouldKeepAlive && (hasContLen || this.useChunkedEncodingByDefault || this.agent);
			if (shouldSendKeepAlive && this.maxRequestsOnConnectionReached) {
				header += "Connection: close\r\n";
			} else if (shouldSendKeepAlive) {
				if (this._keepAliveTimeout === 5000 && this._defaultKeepAlive && !(~~this._maxRequestsPerSocket > 0)) {
					header += "Connection: keep-alive\r\nKeep-Alive: timeout=5\r\n";
				} else {
					header += "Connection: keep-alive\r\n";
					if (this._keepAliveTimeout && this._defaultKeepAlive) {
						const timeoutSeconds = Math.floor(this._keepAliveTimeout / 1000);
						let max = "";
						if (~~this._maxRequestsPerSocket > 0) max = `, max=${this._maxRequestsPerSocket}`;
						header += `Keep-Alive: timeout=${timeoutSeconds}${max}\r\n`;
					}
				}
			} else {
				this._last = true;
				header += "Connection: close\r\n";
			}
		}
		if (!hasContLen && !hasTE) {
			if (!this._hasBody) {
				this.chunkedEncoding = false;
			} else if (!this.useChunkedEncodingByDefault) {
				this._last = true;
			} else if (!hasTrailer && !this._removedContLen && typeof this._contentLength === "number") {
				header += `Content-Length: ${this._contentLength}\r\n`;
			} else if (!this._removedTE) {
				header += "Transfer-Encoding: chunked\r\n";
				this.chunkedEncoding = true;
			} else {
				this._last = true;
			}
		}
		if (this.chunkedEncoding !== true && hasTrailer) throw codedError("ERR_HTTP_TRAILER_INVALID", "Trailers are invalid with this transfer encoding");
		this._header = `${header}\r\n`;
		this._headerSent = false;
		if (hasExpect) this._send("", "latin1", null);
	}

	setHeader(name: string, value: Dynamic): this {
		if (this._header) throw errHeadersSent("set");
		validateHeaderName(name);
		validateHeaderValue(name, value);
		let headers = this[kOutHeaders];
		if (headers === null) this[kOutHeaders] = headers = { __proto__: null };
		headers[lowerHeaderName(name)] = [name, value];
		return this;
	}

	setHeaders(headers: Dynamic): this {
		if (this._header) throw errHeadersSent("set");
		if (!headers || Array.isArray(headers) || typeof headers.keys !== "function" || typeof headers.get !== "function") {
			throw invalidArgType("headers", ["Headers", "Map"], headers);
		}
		const cookies: string[] = [];
		for (const [key, value] of headers) {
			if (key === "set-cookie") {
				if (Array.isArray(value)) cookies.push(...value);
				else cookies.push(value);
				continue;
			}
			this.setHeader(key, value);
		}
		if (cookies.length) this.setHeader("set-cookie", cookies);
		return this;
	}

	appendHeader(name: string, value: Dynamic): this {
		if (this._header) throw errHeadersSent("append");
		validateHeaderName(name);
		validateHeaderValue(name, value);
		const field = name.toLowerCase();
		let headers = this[kOutHeaders];
		if (headers === null) this[kOutHeaders] = headers = { __proto__: null };
		if (headers[field] === undefined) {
			headers[field] = [name, value];
			return this;
		}
		const existing = headers[field][1];
		const values = Array.isArray(existing) ? existing : [existing];
		headers[field][1] = values.concat(value);
		return this;
	}

	getHeader(name: string): Dynamic {
		if (typeof name !== "string") throw invalidArgType("name", "string", name);
		const headers = this[kOutHeaders];
		if (headers === null) return undefined;
		const entry = headers[name.toLowerCase()];
		return entry?.[1];
	}

	getHeaderNames(): string[] {
		return this[kOutHeaders] !== null ? Object.keys(this[kOutHeaders]) : [];
	}

	getRawHeaderNames(): string[] {
		const headers = this[kOutHeaders];
		const names: string[] = [];
		if (headers === null) return names;
		for (const key in headers) names.push(headers[key][0]);
		return names;
	}

	getHeaders(): Dynamic {
		const headers = this[kOutHeaders];
		const ret: Dynamic = { __proto__: null };
		if (headers) {
			for (const key in headers) ret[key] = headers[key][1];
		}
		return ret;
	}

	hasHeader(name: string): boolean {
		if (typeof name !== "string") throw invalidArgType("name", "string", name);
		return this[kOutHeaders] !== null && !!this[kOutHeaders][name.toLowerCase()];
	}

	removeHeader(name: string): void {
		if (typeof name !== "string") throw invalidArgType("name", "string", name);
		if (this._header) throw errHeadersSent("remove");
		const key = name.toLowerCase();
		switch (key) {
			case "connection":
				this._removedConnection = true;
				break;
			case "content-length":
				this._removedContLen = true;
				break;
			case "transfer-encoding":
				this._removedTE = true;
				break;
			case "date":
				this.sendDate = false;
				break;
		}
		if (this[kOutHeaders] !== null) delete this[kOutHeaders][key];
	}

	_implicitHeader(): void {
		throw codedError("ERR_METHOD_NOT_IMPLEMENTED", "The _implicitHeader() method is not implemented");
	}

	addTrailers(headers: Dynamic): void {
		this._trailer = "";
		const entries: [string, Dynamic][] = [];
		if (Array.isArray(headers)) {
			for (const entry of headers) entries.push([entry[0], entry[1]]);
		} else {
			for (const field in headers) {
				if (Object.hasOwn(headers, field)) entries.push([field, headers[field]]);
			}
		}
		for (let [field, value] of entries) {
			validateHeaderName(field, "Trailer name");
			if (Array.isArray(value) && value.length > 1 && !isCookieField(field)) {
				for (let j = 0; j < value.length; j++) {
					if (checkInvalidHeaderChar(value[j])) throw codedError("ERR_INVALID_CHAR", `Invalid character in trailer content ["${field}"]`, TypeError);
					this._trailer += `${field}: ${value[j]}\r\n`;
				}
			} else {
				if (Array.isArray(value)) value = value.join("; ");
				if (checkInvalidHeaderChar(String(value))) throw codedError("ERR_INVALID_CHAR", `Invalid character in trailer content ["${field}"]`, TypeError);
				this._trailer += `${field}: ${value}\r\n`;
			}
		}
	}

	write(chunk: Dynamic, encoding?: Dynamic, callback?: Dynamic): boolean {
		if (typeof encoding === "function") {
			callback = encoding;
			encoding = null;
		}
		const ret = writeChunk(this, chunk, encoding, callback, false);
		if (!ret) this[kNeedDrain] = true;
		return ret;
	}

	end(chunk?: Dynamic, encoding?: Dynamic, callback?: Dynamic): this {
		if (typeof chunk === "function") {
			callback = chunk;
			chunk = null;
			encoding = null;
		} else if (typeof encoding === "function") {
			callback = encoding;
			encoding = null;
		}
		const socket = this.socket;
		let combined: string | Buffer | undefined;
		let didCork = false;
		if (chunk) {
			if (this.finished) {
				onOutgoingError(this, errWriteAfterEnd(), typeof callback !== "function" ? nop : callback);
				return this;
			}
			const canCombine = !this._headerSent && this._hasBody && !this.destroyed &&
				!this.strictContentLength && this._trailer === "" && socket && !socket.destroyed &&
				!socket.connecting && socket._httpMessage === this && socket.writable &&
				!socket.writableCorked && socket.writableLength === 0 && this.outputData.length === 0 &&
				canCombineSocketWrites(socket);
			if (canCombine && !this._header) {
				if (typeof chunk === "string" && wireStringEncoding(encoding, socket)) {
					this._contentLength = Buffer.byteLength(chunk, encoding || undefined);
					this._implicitHeader();
				} else if (!encoding && Buffer.isBuffer(chunk)) {
					this._contentLength = chunk.byteLength;
					this._implicitHeader();
				}
			}
			if (canCombine && this._header && !this._headerSent && this._hasBody) {
				// writeHead has already chosen the framing; keep it, including the final chunk.
				if (typeof chunk === "string" && wireStringEncoding(encoding, socket)) {
					combined = this.chunkedEncoding
						? `${Buffer.byteLength(chunk, encoding).toString(16)}\r\n${chunk}\r\n0\r\n\r\n`
						: chunk;
				} else if (!encoding && Buffer.isBuffer(chunk)) {
					if (this.chunkedEncoding && chunk.length !== 0) {
						const head = Buffer.from(`${this._header}${chunk.byteLength.toString(16)}\r\n`, "latin1");
						combined = Buffer.concat([head, chunk, finalChunkBuf], head.length + chunk.length + finalChunkBuf.length);
					} else if (!this.chunkedEncoding) {
						const head = Buffer.from(this._header, "latin1");
						combined = Buffer.concat([head, chunk], head.length + chunk.length);
					}
				}
			}
			if (combined === undefined) {
				if (socket) {
					socket.cork();
					didCork = true;
				}
				writeChunk(this, chunk, encoding, null, true);
			}
		} else if (this.finished) {
			if (typeof callback === "function") {
				if (!this.writableFinished) this.on("finish", callback);
				else callback(codedError("ERR_STREAM_ALREADY_FINISHED", "Cannot call end after a stream was finished"));
			}
			return this;
		} else if (!this._header) {
			this._contentLength = 0;
			this._implicitHeader();
		}
		if (typeof callback === "function") this.once("finish", callback);
		if (this.strictContentLength && typeof this._contentLength === "number" && !this.chunkedEncoding && this[kBytesWritten] !== this._contentLength) {
			throw codedError("ERR_HTTP_CONTENT_LENGTH_MISMATCH", `Response body's content-length of ${this[kBytesWritten]} byte(s) does not match the content-length of ${this._contentLength} byte(s) set in header`);
		}
		const finish = () => onFinish(this);
		if (combined !== undefined) {
			if (typeof combined !== "string") this._headerSent = true;
			this._send(combined, encoding, finish);
		} else if (this._hasBody && this.chunkedEncoding) {
			this._send(`0\r\n${this._trailer}\r\n`, "latin1", finish);
		} else if (!this._headerSent || this.writableLength || chunk) {
			this._send("", "latin1", finish);
		} else {
			nextTick(finish);
		}
		if (this.socket && (didCork || (this.socket._writableState && this.socket._writableState.corked > 0))) {
			if (this.socket._writableState) this.socket._writableState.corked = 1;
			this.socket.uncork();
		}
		this[kCorked] = 0;
		this.finished = true;
		if (this.outputData.length === 0 && this.socket && this.socket._httpMessage === this) this._finish();
		return this;
	}

	_finish(): void {
		this.emit("prefinish");
	}

	_flush(): void {
		const socket = this.socket;
		if (socket && socket.writable) {
			const ret = this._flushOutput(socket);
			if (this.finished) {
				this._finish();
			} else if (ret && this[kNeedDrain]) {
				this[kNeedDrain] = false;
				this.emit("drain");
			}
		}
	}

	_flushOutput(socket: Dynamic): boolean | undefined {
		const outputLength = this.outputData.length;
		if (outputLength <= 0) return undefined;
		const outputData = this.outputData;
		const first = outputData[0];
		const second = outputLength === 2 ? outputData[1] : null;
		let ret: boolean | undefined;
		if (this.finished && second && first.callback === nop && typeof first.data === "string" &&
			second.encoding === "latin1" && (second.data === "" || second.data === "0\r\n\r\n") &&
			canCombineSocketWrites(socket) && wireStringEncoding(first.encoding, socket)) {
			// An unobserved first write and an ASCII terminator have one encoding and one callback.
			const data = first.data + second.data;
			first.data = null;
			second.data = null;
			ret = socket.write(data, first.encoding, second.callback);
		} else {
			socket.cork();
			for (let i = 0; i < outputLength; i++) {
				const { data, encoding, callback } = outputData[i];
				outputData[i].data = null;
				ret = socket.write(data, encoding, callback);
			}
			socket.uncork();
		}
		this.outputData = [];
		this._onPendingData(-this.outputSize);
		this.outputSize = 0;
		return ret;
	}

	flushHeaders(): void {
		if (!this._header) this._implicitHeader();
		this._send("", "latin1", null);
	}

	pipe(): void {
		this.emit("error", codedError("ERR_STREAM_CANNOT_PIPE", "Cannot pipe, not readable"));
	}
}

// ---------------------------------------------------------------------------------------
// ServerResponse and the server (lib/_http_server.js).
// ---------------------------------------------------------------------------------------

function emitCloseNT(self: OutgoingMessage): void {
	if (!self._closed) {
		self.destroyed = true;
		self._closed = true;
		self.emit("close");
	}
}

function onServerResponseClose(this: Dynamic): void {
	if (this._httpMessage) emitCloseNT(this._httpMessage);
}

export class ServerResponse extends OutgoingMessage {
	req: IncomingMessage;
	statusCode = 200;
	statusMessage: string | undefined = undefined;
	_sent100 = false;
	_expect_continue = false;

	constructor(req: IncomingMessage, options?: Dynamic) {
		super(options);
		if (req.method === "HEAD") this._hasBody = false;
		this.req = req;
		this.sendDate = true;
		if ((req.httpVersionMajor as number) < 1 || (req.httpVersionMinor as number) < 1) {
			this.useChunkedEncodingByDefault = /(?:^|\W)chunked(?:$|\W)/i.test(req.headers.te);
			this.shouldKeepAlive = false;
		}
	}

	assignSocket(socket: Dynamic): void {
		if (socket._httpMessage) throw codedError("ERR_HTTP_SOCKET_ASSIGNED", "ServerResponse has an already assigned socket");
		socket._httpMessage = this;
		socket.on("close", onServerResponseClose);
		this.socket = socket;
		this.emit("socket", socket);
		this._flush();
	}

	detachSocket(socket: Dynamic): void {
		socket.removeListener("close", onServerResponseClose);
		socket._httpMessage = null;
		this.socket = null;
	}

	writeContinue(cb?: Callback): void {
		this._writeRaw("HTTP/1.1 100 Continue\r\n\r\n", "ascii", cb ?? null);
		this._sent100 = true;
	}

	writeProcessing(cb?: Callback): void {
		this._writeRaw("HTTP/1.1 102 Processing\r\n\r\n", "ascii", cb ?? null);
	}

	_implicitHeader(): void {
		this.writeHead(this.statusCode);
	}

	writeHead(statusCode: number, reason?: Dynamic, obj?: Dynamic): this {
		if (this._header) throw errHeadersSent("write");
		const originalStatusCode = statusCode;
		statusCode |= 0;
		if (statusCode < 100 || statusCode > 999) throw codedError("ERR_HTTP_INVALID_STATUS_CODE", `Invalid status code: ${originalStatusCode}`, RangeError);
		let checkMessage = true;
		if (typeof reason === "string") {
			this.statusMessage = reason;
		} else {
			if (!this.statusMessage) {
				this.statusMessage = STATUS_CODES[statusCode] || "unknown";
				checkMessage = false;
			}
			obj ??= reason;
		}
		this.statusCode = statusCode;
		let headers: Dynamic;
		if (this[kOutHeaders]) {
			if (Array.isArray(obj)) {
				if (obj.length && Array.isArray(obj[0])) {
					for (const [k, v] of obj) this.appendHeader(k, v);
				} else {
					if (obj.length % 2 !== 0) throw invalidArgValue("headers", obj);
					for (let n = 0; n < obj.length; n += 2) this.appendHeader(obj[n], obj[n + 1]);
				}
			} else if (obj) {
				for (const k in obj) {
					if (k && Object.hasOwn(obj, k)) this.setHeader(k, obj[k]);
				}
			}
			headers = this[kOutHeaders];
		} else {
			headers = obj;
		}
		if (checkMessage && checkInvalidHeaderChar(this.statusMessage as string)) throw codedError("ERR_INVALID_CHAR", "Invalid character in statusMessage", TypeError);
		const statusLine = statusCode === 200 && this.statusMessage === "OK" ? "HTTP/1.1 200 OK\r\n" : `HTTP/1.1 ${statusCode} ${this.statusMessage}\r\n`;
		if (statusCode === 204 || statusCode === 304 || (statusCode >= 100 && statusCode <= 199)) this._hasBody = false;
		if (this._expect_continue && !this._sent100) this.shouldKeepAlive = false;
		this._storeHeader(statusLine, headers);
		return this;
	}

	writeHeader(statusCode: number, reason?: Dynamic, obj?: Dynamic): this {
		return this.writeHead(statusCode, reason, obj);
	}
}

const badRequestResponse = "HTTP/1.1 400 Bad Request\r\nConnection: close\r\n\r\n";
const requestHeaderFieldsTooLargeResponse = "HTTP/1.1 431 Request Header Fields Too Large\r\nConnection: close\r\n\r\n";
const requestTimeoutResponse = "HTTP/1.1 408 Request Timeout\r\nConnection: close\r\n\r\n";

/** One server connection's state. */
interface ConnectionState {
	socket: Dynamic;
	parser: HTTPParser | null;
	incoming: IncomingMessage[];
	outgoing: ServerResponse[];
	keepAliveTimeoutSet: boolean;
	requestsCount: number;
	/** When the current request's first bytes arrived (`now()`), or -1 between requests. */
	requestStart: number;
	headersDone: boolean;
	/** The request whose body the parser is reading. */
	current: IncomingMessage | null;
}

export function _httpServer(Base: typeof net.Server, connectionEvent: string) {
	return class extends Base {
		timeout = 0;
		maxHeadersCount: number | null = null;
		maxRequestsPerSocket = 0;
		keepAliveTimeout = 5000;
		headersTimeout: number;
		requestTimeout: number;
		connectionsCheckingInterval: number;
		requireHostHeader: boolean;
		joinDuplicateHeaders: boolean;
		rejectNonStandardBodyWrites: boolean;
		maxHeaderSize: number | undefined;
		insecureHTTPParser: boolean | undefined;
		httpAllowHalfOpen = false;
		IncomingMessage: Dynamic;
		ServerResponse: Dynamic;
		[kConnections] = new Set<ConnectionState>();
		[kConnectionsCheckingInterval]: Dynamic = null;

		constructor(options?: Dynamic, requestListener?: Dynamic) {
			if (typeof options === "function") {
				requestListener = options;
				options = {};
			} else if (options == null) {
				options = {};
			} else if (typeof options !== "object") {
				throw invalidArgType("options", "object", options);
			}
			super({ ...options, allowHalfOpen: true, noDelay: options.noDelay ?? true });
			this.IncomingMessage = options.IncomingMessage || IncomingMessage;
			this.ServerResponse = options.ServerResponse || ServerResponse;
			this.maxHeaderSize = options.maxHeaderSize;
			this.insecureHTTPParser = options.insecureHTTPParser;
			this.requestTimeout = options.requestTimeout ?? 300000;
			this.headersTimeout = options.headersTimeout ?? 60000;
			this.connectionsCheckingInterval = options.connectionsCheckingInterval ?? 30000;
			this.requireHostHeader = options.requireHostHeader ?? true;
			this.joinDuplicateHeaders = !!options.joinDuplicateHeaders;
			this.rejectNonStandardBodyWrites = !!options.rejectNonStandardBodyWrites;
			if (this.requestTimeout > 0 && this.headersTimeout > 0 && this.headersTimeout > this.requestTimeout) {
				throw invalidArgValue("headersTimeout", this.headersTimeout, "should be less than or equal to requestTimeout");
			}
			if (requestListener) this.on("request", requestListener);
			this.on(connectionEvent, connectionListener);
			this.on("listening", setupConnectionsTracking);
		}

		close(cb?: Callback): this {
			this.closeIdleConnections();
			if (this[kConnectionsCheckingInterval] !== null) {
				clearInterval(this[kConnectionsCheckingInterval]);
				this[kConnectionsCheckingInterval] = null;
			}
			super.close(cb);
			return this;
		}

		closeAllConnections(): void {
			for (const connection of [...this[kConnections]]) connection.socket.destroy();
		}

		closeIdleConnections(): void {
			for (const connection of [...this[kConnections]]) {
				if (connection.incoming.length === 0 && connection.requestStart === -1 && !connection.socket._httpMessage) connection.socket.destroy();
			}
		}

		setTimeout(msecs: number, callback?: Callback): this {
			this.timeout = msecs;
			if (callback) this.on("timeout", callback);
			return this;
		}

		[EventEmitter.captureRejectionSymbol](err: Dynamic, event: string, ...args: Dynamic[]): void {
			if (event === "request") {
				const res = args[1];
				if (!res.headersSent && !res.writableEnded) {
					for (const name of res.getHeaderNames()) res.removeHeader(name);
					res.statusCode = 500;
					res.end(STATUS_CODES[500]);
				} else {
					res.destroy();
				}
			} else {
				net.Server.prototype[EventEmitter.captureRejectionSymbol].call(this, err, event, ...args);
			}
		}
	};
}

export class Server extends _httpServer(net.Server, "connection") {}

function setupConnectionsTracking(this: Server): void {
	if (this[kConnectionsCheckingInterval] !== null) clearInterval(this[kConnectionsCheckingInterval]);
	if (this.connectionsCheckingInterval <= 0) return;
	const timer = setInterval(checkConnections.bind(this), this.connectionsCheckingInterval);
	timer.unref();
	this[kConnectionsCheckingInterval] = timer;
}

function checkConnections(this: Server): void {
	if (this.headersTimeout === 0 && this.requestTimeout === 0) return;
	const current = now();
	for (const connection of [...this[kConnections]]) {
		if (connection.requestStart === -1) continue;
		const elapsed = current - connection.requestStart;
		const headersExpired = this.headersTimeout > 0 && !connection.headersDone && elapsed > this.headersTimeout;
		const requestExpired = this.requestTimeout > 0 && elapsed > this.requestTimeout;
		if (headersExpired || requestExpired) {
			socketOnError.call(connection.socket, codedError("ERR_HTTP_REQUEST_TIMEOUT", "Request timeout"));
		}
	}
}

function socketOnTimeout(this: Dynamic): void {
	const state: ConnectionState | undefined = this[kState];
	const req = state?.current;
	const reqTimeout = req && !req.complete && req.emit("timeout", this);
	const res = this._httpMessage;
	const resTimeout = res && res.emit("timeout", this);
	const serverTimeout = this.server.emit("timeout", this);
	if (!reqTimeout && !resTimeout && !serverTimeout) this.destroy();
}

function socketOnError(this: Dynamic, e: Dynamic): void {
	this.removeListener("error", socketOnError);
	if (this.listenerCount("error") === 0) this.on("error", nop);
	if (!this.server.emit("clientError", e, this)) {
		// Reply only when no in-flight response has put bytes on the wire.
		if (this.writable && (!this._httpMessage || !this._httpMessage._headerSent)) {
			const response = e.code === "HPE_HEADER_OVERFLOW" ? requestHeaderFieldsTooLargeResponse : e.code === "ERR_HTTP_REQUEST_TIMEOUT" ? requestTimeoutResponse : badRequestResponse;
			this.write(response);
		}
		this.destroy(e);
	}
}

function abortIncoming(incoming: IncomingMessage[]): void {
	while (incoming.length) {
		const req = incoming.shift() as IncomingMessage;
		req.destroy(connResetException("aborted"));
	}
}

const idleServerParsers: HTTPParser[] = [];

function createServerParser(maxSize: number): HTTPParser {
	let parser: HTTPParser;
	const hooks: ParserHooks = {
		onMessageBegin: () => {
			const state: ConnectionState = parser.socket[kState];
			state.requestStart = now();
			state.headersDone = false;
		},
		onHeadersComplete: head => {
			const sock = parser.socket;
			return onServerHeaders(sock.server, sock, sock[kState], head);
		},
		onBody: chunk => {
			const sock = parser.socket;
			const req = sock[kState].current;
			if (req === null || req._dumped) return;
			deliverIncomingBody(req, chunk, sock);
		},
		onMessageComplete: trailers => {
			const state: ConnectionState = parser.socket[kState];
			const req = state.current;
			state.current = null;
			state.requestStart = -1;
			if (req === null) return;
			deliverIncomingComplete(req, trailers);
		},
		onUpgrade: rest => {
			const sock = parser.socket;
			onServerUpgrade(sock.server, sock, sock[kState], rest);
		},
	};
	parser = new HTTPParser(HTTPParser.REQUEST, maxSize, hooks);
	return parser;
}

function allocServerParser(maxSize: number): HTTPParser {
	const reused = idleServerParsers.pop();
	if (reused !== undefined) {
		reused.reinitialize(HTTPParser.REQUEST, maxSize, reused.hooks);
		return reused;
	}
	return createServerParser(maxSize);
}

function releaseServerParser(state: ConnectionState): void {
	const parser = state.parser;
	if (parser !== null) {
		state.parser = null;
		const recycle = parser.socket !== null && idleServerParsers.length < maxIdleHTTPParsers;
		parser.close();
		parser.incoming = null;
		parser.socket = null;
		parser.outgoing = null;
		if (recycle) idleServerParsers.push(parser);
	}
}

function serverSocketOnData(this: Dynamic, d: Buffer): void {
	const p: HTTPParser | null = this[kState].parser;
	if (p === null) return;
	const ret = p.execute(d);
	if (ret instanceof Error) {
		ret.bytesParsed = d.length;
		ret.rawPacket = d;
		socketOnError.call(this, ret);
	}
}

function serverSocketOnEnd(this: Dynamic): void {
	const state: ConnectionState = this[kState];
	const server: Server = this.server;
	const p = state.parser;
	if (p !== null) {
		const ret = p.finish();
		if (ret instanceof Error) {
			socketOnError.call(this, ret);
			return;
		}
	}
	if (!server.httpAllowHalfOpen) {
		abortIncoming(state.incoming);
		if (this.writable) this.end();
	} else if (state.outgoing.length) {
		state.outgoing[state.outgoing.length - 1]._last = true;
	} else if (this._httpMessage) {
		this._httpMessage._last = true;
	} else if (this.writable) {
		this.end();
	}
}

function serverSocketOnClose(this: Dynamic): void {
	const state: ConnectionState = this[kState];
	this.server[kConnections].delete(state);
	releaseServerParser(state);
	abortIncoming(state.incoming);
}

function serverSocketOnDrain(this: Dynamic): void {
	const msg = this._httpMessage;
	if (msg && !msg.finished && msg[kNeedDrain]) {
		msg[kNeedDrain] = false;
		msg.emit("drain");
	}
}

function serverSocketOnResume(this: Dynamic): void {
	this._paused = false;
}

function connectionListener(this: Server, socket: Dynamic): void {
	_connectionListenerInternal(this, socket);
}

function _connectionListenerInternal(server: Server, socket: Dynamic): void {
	socket.server = server;
	if (server.timeout && typeof socket.setTimeout === "function") socket.setTimeout(server.timeout);
	socket.on("timeout", socketOnTimeout);
	const state: ConnectionState = {
		socket,
		parser: null,
		incoming: [],
		outgoing: [],
		keepAliveTimeoutSet: false,
		requestsCount: 0,
		requestStart: -1,
		headersDone: false,
		current: null,
	};
	socket[kState] = state;
	const parser = allocServerParser(server.maxHeaderSize || maxHeaderSize);
	parser.socket = socket;
	if (typeof server.maxHeadersCount === "number" && server.maxHeadersCount > 0) parser.maxHeaderPairs = server.maxHeadersCount << 1;
	state.parser = parser;
	socket.parser = parser;
	server[kConnections].add(state);
	socket.on("data", serverSocketOnData);
	socket.on("end", serverSocketOnEnd);
	socket.on("close", serverSocketOnClose);
	socket.on("drain", serverSocketOnDrain);
	socket.on("error", socketOnError);
	socket.on("resume", serverSocketOnResume);
}

function onServerHeaders(server: Server, socket: Dynamic, state: ConnectionState, head: Head): number {
	state.headersDone = true;
	const req: IncomingMessage = new server.IncomingMessage(socket);
	req.httpVersionMajor = head.versionMajor;
	req.httpVersionMinor = head.versionMinor;
	req.httpVersion = `${head.versionMajor}.${head.versionMinor}`;
	req.rawHeaders = head.rawHeaders;
	req[kHeadersCount] = head.headersCount;
	req.method = head.method;
	req.url = head.url;
	req.upgrade = head.upgrade;
	req.joinDuplicateHeaders = server.joinDuplicateHeaders;
	if (head.upgrade) {
		const eventName = head.method === "CONNECT" ? "connect" : "upgrade";
		if (server.listenerCount(eventName) > 0) {
			state.current = req;
			return UPGRADE;
		}
		req.upgrade = false;
	}
	state.current = req;
	state.incoming.push(req);
	if (state.keepAliveTimeoutSet) {
		socket.setTimeout(0);
		state.keepAliveTimeoutSet = false;
	}
	const res: ServerResponse = new server.ServerResponse(
		req,
		socket.writableHighWaterMark === getDefaultHighWaterMark(false) && !server.rejectNonStandardBodyWrites
			? undefined
			: { highWaterMark: socket.writableHighWaterMark, rejectNonStandardBodyWrites: server.rejectNonStandardBodyWrites },
	);
	res._keepAliveTimeout = server.keepAliveTimeout;
	res._maxRequestsPerSocket = server.maxRequestsPerSocket;
	res.shouldKeepAlive = head.shouldKeepAlive && res.shouldKeepAlive;
	if (server.maxRequestsPerSocket > 0) {
		state.requestsCount++;
		res.maxRequestsOnConnectionReached = server.maxRequestsPerSocket <= state.requestsCount;
	}
	if (socket._httpMessage) state.outgoing.push(res);
	else res.assignSocket(socket);
	res.on("finish", serverResOnFinish);
	if (server.maxRequestsPerSocket > 0 && state.requestsCount > server.maxRequestsPerSocket) {
		res.writeHead(503);
		res.end();
		return 0;
	}
	if (server.requireHostHeader && head.versionMajor === 1 && head.versionMinor === 1 && !head.hasHost) {
		res.writeHead(400, ["Connection", "close"]);
		res.end();
		return 0;
	}
	if (head.expect && head.versionMajor === 1 && head.versionMinor === 1) {
		const expect = String(req.headers.expect);
		if (/(?:^|\W)100-continue(?:$|\W)/i.test(expect)) {
			res._expect_continue = true;
			if (server.listenerCount("checkContinue") > 0) {
				server.emit("checkContinue", req, res);
			} else {
				res.writeContinue();
				server.emit("request", req, res);
			}
		} else if (server.listenerCount("checkExpectation") > 0) {
			server.emit("checkExpectation", req, res);
		} else {
			res.writeHead(417);
			res.end();
		}
	} else {
		server.emit("request", req, res);
	}
	return BODY;
}

function onServerUpgrade(server: Server, socket: Dynamic, state: ConnectionState, rest: Buffer): void {
	const req = state.current as IncomingMessage;
	state.current = null;
	state.requestStart = -1;
	socket.removeAllListeners("data");
	socket.removeAllListeners("end");
	socket.removeAllListeners("timeout");
	socket.removeListener("error", socketOnError);
	releaseServerParser(state);
	socket.parser = null;
	server[kConnections].delete(state);
	socket.readableFlowing = null;
	const eventName = req.method === "CONNECT" ? "connect" : "upgrade";
	server.emit(eventName, req, socket, Buffer.from(rest));
}

function serverResOnFinish(this: ServerResponse): void {
	const socket = this.socket;
	if (!socket) return;
	const state: ConnectionState = socket[kState];
	const server: Server = socket.server;
	const req = this.req;
	const index = state.incoming.indexOf(req);
	if (index !== -1) state.incoming.splice(index, 1);
	if (!req._consuming && !req._readableState.resumeScheduled) req._dump();
	this.detachSocket(socket);
	nextTick(emitCloseNT, this);
	if (this._last) {
		if (typeof socket.destroySoon === "function") socket.destroySoon();
		else socket.end();
	} else if (state.outgoing.length === 0) {
		if (!socket.destroyed && !socket.writableEnded && server.keepAliveTimeout && typeof socket.setTimeout === "function") {
			socket.setTimeout(server.keepAliveTimeout);
			state.keepAliveTimeoutSet = true;
		}
	} else {
		const next = state.outgoing.shift();
		if (next) next.assignSocket(socket);
	}
}

export function createServer(options?: Dynamic, requestListener?: Dynamic): Server {
	return new Server(options, requestListener);
}

// ---------------------------------------------------------------------------------------
// Agent (lib/_http_agent.js).
// ---------------------------------------------------------------------------------------

function freeSocketErrorListener(this: Dynamic): void {
	this.destroy();
	this.emit("agentRemove");
}

function setRequestSocket(agent: Agent, req: ClientRequest, socket: Dynamic): void {
	req.onSocket(socket);
	const agentTimeout = agent.options.timeout || 0;
	if (req.timeout === undefined || req.timeout === agentTimeout) return;
	socket.setTimeout(req.timeout);
}

function installListeners(agent: Agent, s: Dynamic, options: Dynamic): void {
	function onFree(): void {
		agent.emit("free", s, options);
	}
	s.on("free", onFree);
	function onClose(): void {
		agent.totalSocketCount--;
		agent.removeSocket(s, options);
		s.removeListener("agentRemove", onRemove);
	}
	s.on("close", onClose);
	function onTimeout(): void {
		const free = agent.freeSockets[agent.getName(options)];
		if (free?.includes(s)) s.destroy();
	}
	s.on("timeout", onTimeout);
	function onRemove(): void {
		agent.totalSocketCount--;
		agent.removeSocket(s, options);
		s.removeListener("close", onClose);
		s.removeListener("free", onFree);
		s.removeListener("timeout", onTimeout);
		s.removeListener("agentRemove", onRemove);
	}
	s.on("agentRemove", onRemove);
}

function agentName(options: Dynamic): string {
	let name = options.host || "localhost";
	name += ":";
	if (options.port) name += options.port;
	name += ":";
	if (options.localAddress) name += options.localAddress;
	if (options.family === 4 || options.family === 6) name += `:${options.family}`;
	if (options.socketPath) name += `:${options.socketPath}`;
	return name;
}

export class Agent extends EventEmitter {
	static defaultMaxSockets = Number.POSITIVE_INFINITY;
	defaultPort = 80;
	protocol = "http:";
	options: Dynamic;
	requests: Dynamic = { __proto__: null };
	sockets: Dynamic = { __proto__: null };
	freeSockets: Dynamic = { __proto__: null };
	keepAliveMsecs: number;
	keepAlive: boolean;
	maxSockets: number;
	maxFreeSockets: number;
	scheduling: string;
	maxTotalSockets: number;
	totalSocketCount = 0;

	constructor(options?: Dynamic) {
		super();
		this.options = { __proto__: null, ...options };
		if (this.options.noDelay === undefined) this.options.noDelay = true;
		this.options.path = null;
		this.keepAliveMsecs = this.options.keepAliveMsecs || 1000;
		this.keepAlive = this.options.keepAlive || false;
		this.maxSockets = this.options.maxSockets || Agent.defaultMaxSockets;
		this.maxFreeSockets = this.options.maxFreeSockets || 256;
		this.scheduling = this.options.scheduling || "lifo";
		this.maxTotalSockets = this.options.maxTotalSockets ?? Number.POSITIVE_INFINITY;
		if (this.scheduling !== "fifo" && this.scheduling !== "lifo") throw invalidArgValue("scheduling", this.scheduling, "must be one of: 'fifo', 'lifo'");
		this.on("free", agentOnFree);
	}

	createConnection(...args: Dynamic[]): Dynamic {
		return net.createConnection(...args);
	}

	getName(options: Dynamic = {}): string {
		return agentName(options);
	}

	addRequest(req: ClientRequest, options: Dynamic, port?: number, localAddress?: string): void {
		options = typeof options === "string"
			? { __proto__: null, host: options, port, localAddress, ...this.options }
			: { __proto__: null, ...options, ...this.options };
		if (options.socketPath) options.path = options.socketPath;
		if (this.protocol === "https:" && options.servername == null) {
			let host = req.getHeader("host") || options.host;
			if (typeof host !== "string") throw invalidArgType("options.headers.host", "string", host);
			if (host.startsWith("[")) {
				const end = host.indexOf("]");
				if (end !== -1) host = host.slice(1, end);
			} else {
				const portSeparator = host.indexOf(":");
				if (portSeparator !== -1 && portSeparator === host.lastIndexOf(":")) host = host.slice(0, portSeparator);
			}
			options.servername = net.isIP(host) ? "" : host;
		}
		const getName = this.getName;
		const name = getName === baseAgentGetName ? agentName(options) : Reflect.apply(getName, this, [options]);
		if (!this.sockets[name]) this.sockets[name] = [];
		const freeSockets = this.freeSockets[name];
		let socket: Dynamic;
		if (freeSockets) {
			while (freeSockets.length && freeSockets[0].destroyed) freeSockets.shift();
			socket = this.scheduling === "fifo" ? freeSockets.shift() : freeSockets.pop();
			if (!freeSockets.length) delete this.freeSockets[name];
		}
		const freeLen = freeSockets ? freeSockets.length : 0;
		const sockLen = freeLen + this.sockets[name].length;
		if (socket) {
			this.reuseSocket(socket, req);
			setRequestSocket(this, req, socket);
			this.sockets[name].push(socket);
		} else if (sockLen < this.maxSockets && this.totalSocketCount < this.maxTotalSockets) {
			const onSocket = (err: Dynamic, s: Dynamic) => {
				if (err) req.onSocket(s, err);
				else setRequestSocket(this, req, s);
			};
			const createSocket = this.createSocket;
			if (createSocket === baseAgentCreateSocket && getName === baseAgentGetName) {
				// No override could retain this options object. Reapply the agent's options
				// as createSocket normally does, without copying the request options twice.
				this.#createSocket(Object.assign(options, this.options), onSocket);
			} else {
				Reflect.apply(createSocket, this, [req, options, onSocket]);
			}
		} else {
			if (!this.requests[name]) this.requests[name] = [];
			this.requests[name].push(req);
		}
	}

	createSocket(_req: ClientRequest, options: Dynamic, cb: (err: Dynamic, socket?: Dynamic) => void): void {
		this.#createSocket({ __proto__: null, ...options, ...this.options }, cb);
	}

	#createSocket(options: Dynamic, cb: (err: Dynamic, socket?: Dynamic) => void): void {
		if (options.socketPath) options.path = options.socketPath;
		const name = this.getName(options);
		options._agentKey = name;
		options.encoding = null;
		let called = false;
		const oncreate = (err: Dynamic, s?: Dynamic) => {
			if (called) return;
			called = true;
			if (err) {
				cb(err);
				return;
			}
			if (!this.sockets[name]) this.sockets[name] = [];
			this.sockets[name].push(s);
			this.totalSocketCount++;
			installListeners(this, s, options);
			cb(null, s);
		};
		if (this.keepAlive) {
			options.keepAlive = this.keepAlive;
			options.keepAliveInitialDelay = this.keepAliveMsecs;
		}
		const newSocket = this.createConnection(options, oncreate);
		if (newSocket) oncreate(null, newSocket);
	}

	removeSocket(s: Dynamic, options: Dynamic): void {
		const name = this.getName(options);
		const sets = [this.sockets];
		if (!s.writable) sets.push(this.freeSockets);
		for (const sockets of sets) {
			const list = sockets[name];
			if (list) {
				const index = list.indexOf(s);
				if (index !== -1) {
					list.splice(index, 1);
					if (list.length === 0) delete sockets[name];
				}
			}
		}
		const requests = this.requests[name];
		if (requests?.length && options) {
			const req = requests[0];
			const sockLen = (this.sockets[name]?.length ?? 0) + (this.freeSockets[name]?.length ?? 0);
			if (sockLen < this.maxSockets && this.totalSocketCount < this.maxTotalSockets) {
				this.createSocket(req, options, (err: Dynamic, socket: Dynamic) => {
					if (err) {
						const index = requests.indexOf(req);
						if (index !== -1) requests.splice(index, 1);
						req.onSocket(socket, err);
					} else {
						socket.emit("free");
					}
				});
			}
		}
	}

	keepSocketAlive(socket: Dynamic): boolean {
		socket.setKeepAlive(true, this.keepAliveMsecs);
		socket.unref();
		let agentTimeout = this.options.timeout || 0;
		let canKeepSocketAlive = true;
		const res = socket._httpMessage?.res;
		if (res) {
			const hint = res.headers["keep-alive"];
			if (hint) {
				const match = /^timeout=(\d+)/.exec(hint);
				if (match) {
					const serverHintTimeout = Number.parseInt(match[1], 10) * 1000 - 1000;
					if (serverHintTimeout < agentTimeout) agentTimeout = serverHintTimeout;
					if (serverHintTimeout <= 0) canKeepSocketAlive = false;
				}
			}
		}
		if (canKeepSocketAlive && socket.timeout !== agentTimeout) socket.setTimeout(agentTimeout);
		return canKeepSocketAlive;
	}

	reuseSocket(socket: Dynamic, req: ClientRequest): void {
		req.reusedSocket = true;
		socket.ref();
	}

	destroy(): void {
		for (const set of [this.freeSockets, this.sockets]) {
			for (const key in set) {
				for (const socket of [...set[key]]) socket.destroy();
			}
		}
	}
}

function agentOnFree(this: Agent, socket: Dynamic, options: Dynamic): void {
	const name = this.getName(options);
	if (!socket.writable) {
		socket.destroy();
		return;
	}
	const requests = this.requests[name];
	if (requests?.length) {
		const req = requests.shift();
		setRequestSocket(this, req, socket);
		if (requests.length === 0) delete this.requests[name];
		return;
	}
	const req = socket._httpMessage;
	if (!req || !req.shouldKeepAlive || !this.keepAlive) {
		socket.destroy();
		return;
	}
	const freeSockets = this.freeSockets[name] || [];
	const freeLen = freeSockets.length;
	let count = freeLen;
	if (this.sockets[name]) count += this.sockets[name].length;
	if (this.totalSocketCount > this.maxTotalSockets || count > this.maxSockets || freeLen >= this.maxFreeSockets || !this.keepSocketAlive(socket)) {
		socket.destroy();
		return;
	}
	this.freeSockets[name] = freeSockets;
	socket._httpMessage = null;
	this.removeSocket(socket, options);
	freeSockets.push(socket);
}

const baseAgentGetName = Agent.prototype.getName;
const baseAgentCreateSocket = Agent.prototype.createSocket;

export let globalAgent = new Agent({ keepAlive: true, scheduling: "lifo", timeout: 5000 });

// ---------------------------------------------------------------------------------------
// ClientRequest (lib/_http_client.js).
// ---------------------------------------------------------------------------------------

function validateHost(host: unknown, name: string): string | undefined {
	if (host !== null && host !== undefined && typeof host !== "string") throw invalidArgType(`options.${name}`, ["string", "undefined", "null"], host);
	return host as string | undefined;
}

function emitErrorEvent(request: ClientRequest, error: Dynamic): void {
	request.emit("error", error);
}

function urlStringOptions(input: string): Dynamic {
	const parts = native.simpleHttpUrl(input);
	if (parts == null) return urlToHttpOptions(new URL(input));
	const pathname = input.slice(parts[1]);
	return {
		__proto__: null,
		protocol: "http:",
		hostname: input.slice(7, parts[0]),
		hash: "",
		search: "",
		pathname,
		path: pathname,
		href: input,
		port: parts[2],
	};
}

export class ClientRequest extends OutgoingMessage {
	method: string;
	path: string;
	host: string;
	protocol: string;
	timeout: number | undefined = undefined;
	socketPath: string | undefined;
	maxHeaderSize: number | undefined;
	insecureHTTPParser: boolean | undefined;
	joinDuplicateHeaders: boolean | undefined;
	res: IncomingMessage | null = null;
	aborted = false;
	timeoutCb: Dynamic = null;
	upgradeOrConnect = false;
	parser: HTTPParser | null = null;
	maxHeadersCount: number | null = null;
	reusedSocket = false;
	_ended = false;

	constructor(input: Dynamic, options?: Dynamic, cb?: Dynamic, transportAgent?: Agent) {
		super();
		if (typeof input === "string") {
			input = urlStringOptions(input);
		} else if (input instanceof URL) {
			input = urlToHttpOptions(input);
		} else {
			cb = options;
			options = input;
			input = null;
		}
		if (typeof options === "function") {
			cb = options;
			options = input ?? { __proto__: null };
		} else if (options == null) {
			options = input ?? { __proto__: null };
		} else {
			options = Object.assign(input ?? { __proto__: null }, options);
		}
		let agent = options.agent;
		const defaultAgent = transportAgent || options._defaultAgent || globalAgent;
		if (agent === false) {
			agent = new defaultAgent.constructor();
		} else if (agent === null || agent === undefined) {
			if (typeof options.createConnection !== "function") agent = defaultAgent;
		} else if (typeof agent.addRequest !== "function") {
			throw invalidArgType("options.agent", ["Agent-like Object", "undefined", "false"], agent);
		}
		this.agent = agent;
		const protocol = options.protocol || defaultAgent.protocol;
		let expectedProtocol = defaultAgent.protocol;
		if (this.agent?.protocol) expectedProtocol = this.agent.protocol;
		if (options.path) {
			const path = String(options.path);
			if (hasInvalidPathChar(path)) throw codedError("ERR_UNESCAPED_CHARACTERS", "Request path contains unescaped characters", TypeError);
		}
		if (protocol !== expectedProtocol) throw codedError("ERR_INVALID_PROTOCOL", `Protocol "${protocol}" not supported. Expected "${expectedProtocol}"`, TypeError);
		const defaultPort = options.defaultPort || this.agent?.defaultPort || defaultAgent.defaultPort;
		const port = options.port || defaultPort || 80;
		const host = validateHost(options.hostname, "hostname") || validateHost(options.host, "host") || "localhost";
		options.port = port;
		options.host = host;
		const setHost = options.setHost === undefined || Boolean(options.setHost);
		this.socketPath = options.socketPath;
		if (options.timeout !== undefined) this.timeout = options.timeout;
		const signal = options.signal;
		delete options.signal;
		let method = options.method;
		const methodIsString = typeof method === "string";
		if (method !== null && method !== undefined && !methodIsString) throw invalidArgType("options.method", "string", method);
		if (!method) {
			method = "GET";
		} else if (knownMethods[method] !== true) {
			if (!checkIsHttpToken(method)) throw codedError("ERR_INVALID_HTTP_TOKEN", `Method must be a valid HTTP token ["${method}"]`, TypeError);
			method = method.toUpperCase();
		}
		this.method = method;
		this.maxHeaderSize = options.maxHeaderSize;
		this.insecureHTTPParser = options.insecureHTTPParser;
		this.joinDuplicateHeaders = options.joinDuplicateHeaders;
		this.path = options.path || "/";
		if (cb) this.once("response", cb);
		this.useChunkedEncodingByDefault = !(method === "GET" || method === "HEAD" || method === "DELETE" || method === "OPTIONS" || method === "TRACE" || method === "CONNECT");
		this.host = host;
		this.protocol = protocol;
		if (this.agent) {
			if (!this.agent.keepAlive && !Number.isFinite(this.agent.maxSockets)) {
				this._last = true;
				this.shouldKeepAlive = false;
			} else {
				this._last = false;
				this.shouldKeepAlive = true;
			}
		}
		const headersArray = Array.isArray(options.headers);
		if (!headersArray) {
			const hasOptHeaders = !!options.headers;
			if (hasOptHeaders) {
				const headers = options.headers;
				for (const key in headers) {
					if (Object.hasOwn(headers, key)) this.setHeader(key, headers[key]);
				}
			}
			if (host && setHost && (!hasOptHeaders || !this.getHeader("host"))) {
				let hostHeader = host;
				const posColon = hostHeader.indexOf(":");
				if (posColon !== -1 && hostHeader.includes(":", posColon + 1) && hostHeader.charCodeAt(0) !== 91) hostHeader = `[${hostHeader}]`;
				if (port && +port !== defaultPort) hostHeader += `:${port}`;
				if (!hasOptHeaders && this.setHeader === OutgoingMessage.prototype.setHeader && !checkInvalidHeaderChar(hostHeader)) {
					this[kOutHeaders] = { __proto__: null, host: ["Host", hostHeader] };
				} else {
					this.setHeader("Host", hostHeader);
				}
			}
			if (options.auth && (!hasOptHeaders || !this.getHeader("Authorization"))) this.setHeader("Authorization", `Basic ${Buffer.from(options.auth).toString("base64")}`);
			if (hasOptHeaders && this.getHeader("expect")) this._storeHeader(`${this.method} ${this.path} HTTP/1.1\r\n`, this[kOutHeaders]);
		} else {
			this._storeHeader(`${this.method} ${this.path} HTTP/1.1\r\n`, options.headers);
		}
		if (signal) {
			const onAbort = () => this.destroy(Object.assign(new Error("The operation was aborted"), { name: "AbortError", code: "ABORT_ERR", cause: signal.reason }));
			if (signal.aborted) nextTick(onAbort);
			else {
				signal.addEventListener("abort", onAbort, { once: true });
				this.once("close", () => signal.removeEventListener("abort", onAbort));
			}
		}
		if (this.agent) {
			this.agent.addRequest(this, options);
		} else {
			this._last = true;
			this.shouldKeepAlive = false;
			let opts = options;
			if (opts.path || opts.socketPath) {
				opts = { ...options };
				if (opts.socketPath) opts.path = opts.socketPath;
				else if (opts.path) opts.path = undefined;
			}
			if (typeof opts.createConnection === "function") {
				let called = false;
				const oncreate = (err: Dynamic, socket?: Dynamic) => {
					if (called) return;
					called = true;
					if (err) nextTick(() => this.emit("error", err));
					else this.onSocket(socket);
				};
				try {
					const newSocket = opts.createConnection(opts, oncreate);
					if (newSocket) oncreate(null, newSocket);
				} catch (err) {
					oncreate(err);
				}
			} else {
				this.onSocket(net.createConnection(opts));
			}
		}
	}

	_implicitHeader(): void {
		if (this._header) throw errHeadersSent("render");
		this._storeHeader(`${this.method} ${this.path} HTTP/1.1\r\n`, this[kOutHeaders]);
	}

	abort(): void {
		if (this.aborted) return;
		this.aborted = true;
		nextTick(() => this.emit("abort"));
		this.destroy();
	}

	destroy(err?: Dynamic): this {
		if (this.destroyed) return this;
		this.destroyed = true;
		if (this.res) this.res._dump();
		this[kError] = err;
		this.socket?.destroy(err);
		return this;
	}

	onSocket(socket: Dynamic, err?: Dynamic): void {
		nextTick(onSocketNT, this, socket, err);
	}

	setTimeout(msecs: number, callback?: () => void): this {
		if (callback) this.once("timeout", callback);
		this.timeout = msecs;
		const apply = (sock: Dynamic) => {
			if (this.timeoutCb !== null) sock.removeListener("timeout", this.timeoutCb);
			this.timeoutCb = () => this.emit("timeout");
			sock.setTimeout(msecs);
			if (msecs !== 0) sock.once("timeout", this.timeoutCb);
		};
		if (this.socket) apply(this.socket);
		else this.once("socket", (sock: Dynamic) => (sock.connecting ? sock.once("connect", () => apply(sock)) : apply(sock)));
		return this;
	}

	setNoDelay(noDelay?: boolean): void {
		if (this.socket) this.socket.setNoDelay(noDelay);
		else this.once("socket", (sock: Dynamic) => sock.setNoDelay(noDelay));
	}

	setSocketKeepAlive(enable?: boolean, initialDelay?: number): void {
		if (this.socket) this.socket.setKeepAlive(enable, initialDelay);
		else this.once("socket", (sock: Dynamic) => sock.setKeepAlive(enable, initialDelay));
	}

	clearTimeout(cb?: () => void): void {
		this.setTimeout(0, cb);
	}
}

function destroyRequest(req: ClientRequest, err: Dynamic): void {
	if (!req.aborted && !err) err = connResetException("socket hang up");
	if (err) emitErrorEvent(req, err);
	req._closed = true;
	req.emit("close");
}

function onSocketNT(req: ClientRequest, socket: Dynamic, err: Dynamic): void {
	if (req.destroyed || err) {
		req.destroyed = true;
		if (!err && req.agent && !socket.destroyed) {
			socket.emit("free");
		} else if (socket) {
			finished(socket.destroy(err || req[kError]), (er: Dynamic) => {
				if (er?.code === "ERR_STREAM_PREMATURE_CLOSE") er = null;
				destroyRequest(req, er || err);
			});
			return;
		}
		destroyRequest(req, err || req[kError]);
		return;
	}
	tickOnSocket(req, socket);
	req._flush();
}

let maxIdleHTTPParsers = 1000;
const idleClientParsers: HTTPParser[] = [];

function createClientParser(maxSize: number): HTTPParser {
	let parser: HTTPParser;
	const hooks: ParserHooks = {
		onHeadersComplete: head => parserOnIncomingClient(parser, parser.socket, head),
		onBody: chunk => {
			const res = parser.incoming;
			if (res === null || res._dumped) return;
			deliverIncomingBody(res, chunk, parser.socket);
		},
		onMessageComplete: trailers => {
			const res: IncomingMessage | null = parser.incoming;
			if (res === null) return;
			deliverIncomingComplete(res, trailers);
		},
		onUpgrade: rest => {
			parser.upgradeHead = rest;
		},
	};
	parser = new HTTPParser(HTTPParser.RESPONSE, maxSize, hooks);
	return parser;
}

function allocClientParser(maxSize: number): HTTPParser {
	const reused = idleClientParsers.pop();
	if (reused !== undefined) {
		reused.reinitialize(HTTPParser.RESPONSE, maxSize, reused.hooks);
		return reused;
	}
	return createClientParser(maxSize);
}

function tickOnSocket(req: ClientRequest, socket: Dynamic): void {
	req.socket = socket;
	const parser = allocClientParser(req.maxHeaderSize || maxHeaderSize);
	parser.socket = socket;
	parser.outgoing = req;
	req.parser = parser;
	socket.parser = parser;
	socket._httpMessage = req;
	if (typeof req.maxHeadersCount === "number" && req.maxHeadersCount > 0) parser.maxHeaderPairs = req.maxHeadersCount << 1;
	socket.removeListener("error", freeSocketErrorListener);
	socket.on("error", socketErrorListener);
	socket.on("data", socketOnData);
	socket.on("end", socketOnEnd);
	socket.on("close", socketCloseListener);
	socket.on("drain", ondrain);
	if (req.timeout !== undefined || req.agent?.options?.timeout) listenSocketTimeout(req);
	req.emit("socket", socket);
}

function clientSocketTimeout(this: Dynamic): void {
	const req: ClientRequest | null | undefined = this._httpMessage;
	if (req) req.emit("timeout");
}

function listenSocketTimeout(req: ClientRequest): void {
	if (req.timeoutCb) return;
	req.timeoutCb = clientSocketTimeout;
	if (req.socket) req.socket.once("timeout", clientSocketTimeout);
	if (req.timeout !== undefined) req.socket.setTimeout(req.timeout);
}

function ondrain(this: Dynamic): void {
	const msg = this._httpMessage;
	if (msg && !msg.finished && msg[kNeedDrain]) {
		msg[kNeedDrain] = false;
		msg.emit("drain");
	}
}

function freeParser(parser: HTTPParser | null, req: ClientRequest | null, socket: Dynamic): void {
	if (parser) {
		const recycle = parser.response && parser.socket !== null && idleClientParsers.length < maxIdleHTTPParsers;
		parser.close();
		parser.incoming = null;
		parser.socket = null;
		parser.outgoing = null;
		if (recycle) idleClientParsers.push(parser);
	}
	if (req && req.parser === parser) req.parser = null;
	if (socket) socket.parser = null;
}

function socketCloseListener(this: Dynamic): void {
	const socket = this;
	const req: ClientRequest = socket._httpMessage;
	const parser: HTTPParser | null = socket.parser;
	const res = req.res;
	req.destroyed = true;
	if (res) {
		if (!res.complete) res.destroy(connResetException("aborted"));
		req._closed = true;
		req.emit("close");
		if (!res.aborted && res.readable) res.push(null);
	} else {
		if (!req.socket._hadError) {
			req.socket._hadError = true;
			emitErrorEvent(req, connResetException("socket hang up"));
		}
		req._closed = true;
		req.emit("close");
	}
	if (req.outputData) req.outputData.length = 0;
	if (parser) {
		parser.finish();
		freeParser(parser, req, socket);
	}
}

function socketErrorListener(this: Dynamic, err: Dynamic): void {
	const socket = this;
	const req: ClientRequest = socket._httpMessage;
	if (req) {
		req.socket._hadError = true;
		emitErrorEvent(req, err);
	}
	const parser: HTTPParser | null = socket.parser;
	if (parser) {
		parser.finish();
		freeParser(parser, req, socket);
	}
	socket.removeListener("data", socketOnData);
	socket.removeListener("end", socketOnEnd);
	socket.destroy();
}

function socketOnEnd(this: Dynamic): void {
	const socket = this;
	const req: ClientRequest = this._httpMessage;
	const parser: HTTPParser | null = this.parser;
	if (!req.res && !req.socket._hadError) {
		req.socket._hadError = true;
		emitErrorEvent(req, connResetException("socket hang up"));
	}
	if (parser) {
		parser.finish();
		freeParser(parser, req, socket);
	}
	socket.destroy();
}

function socketOnData(this: Dynamic, d: Buffer): void {
	const socket = this;
	const req: ClientRequest = this._httpMessage;
	const parser: HTTPParser = this.parser;
	const ret = parser.execute(d);
	if (ret instanceof Error) {
		ret.bytesParsed = d.length;
		ret.rawPacket = d;
		freeParser(parser, req, socket);
		socket.destroy();
		req.socket._hadError = true;
		emitErrorEvent(req, ret);
		return;
	}
	const res = parser.incoming;
	if (res && res.upgrade && parser.upgradeHead !== undefined) {
		const bodyHead = Buffer.from(parser.upgradeHead);
		socket.removeListener("data", socketOnData);
		socket.removeListener("end", socketOnEnd);
		socket.removeListener("drain", ondrain);
		freeParser(parser, req, socket);
		const eventName = req.method === "CONNECT" ? "connect" : "upgrade";
		if (req.listenerCount(eventName) > 0) {
			req.upgradeOrConnect = true;
			socket.emit("agentRemove");
			socket.removeListener("close", socketCloseListener);
			socket.removeListener("error", socketErrorListener);
			socket._httpMessage = null;
			socket.readableFlowing = null;
			req.emit(eventName, res, socket, bodyHead);
			req.destroyed = true;
			req._closed = true;
			req.emit("close");
		} else {
			socket.destroy();
		}
	} else if (res && res.complete && !(res.statusCode !== null && res.statusCode >= 100 && res.statusCode < 200)) {
		socket.removeListener("data", socketOnData);
		socket.removeListener("end", socketOnEnd);
		socket.removeListener("drain", ondrain);
		freeParser(parser, req, socket);
	}
}

function parserOnIncomingClient(parser: HTTPParser, socket: Dynamic, head: Head): number {
	const req: ClientRequest = socket._httpMessage;
	if (req.res) {
		socket.destroy();
		return SKIP_BODY;
	}
	const res = new IncomingMessage(socket);
	res.httpVersionMajor = head.versionMajor;
	res.httpVersionMinor = head.versionMinor;
	res.httpVersion = `${head.versionMajor}.${head.versionMinor}`;
	res.rawHeaders = head.rawHeaders;
	res[kHeadersCount] = head.headersCount;
	res.statusCode = head.statusCode;
	res.statusMessage = head.statusMessage;
	res.joinDuplicateHeaders = !!req.joinDuplicateHeaders;
	res.upgrade = head.upgrade || (req.method === "CONNECT" && head.statusCode >= 200 && head.statusCode < 300);
	parser.incoming = res;
	if (res.upgrade && (head.statusCode === 101 || req.method === "CONNECT")) {
		req.res = res;
		res.req = req;
		return UPGRADE;
	}
	res.upgrade = false;
	const status = head.statusCode;
	if (status >= 100 && status < 200 && status !== 101) {
		parser.incoming = null;
		if (status === 100) req.emit("continue");
		req.emit("information", {
			statusCode: status,
			statusMessage: head.statusMessage,
			httpVersion: res.httpVersion,
			httpVersionMajor: head.versionMajor,
			httpVersionMinor: head.versionMinor,
			headers: res.headers,
			rawHeaders: head.rawHeaders,
		});
		return SKIP_BODY;
	}
	if (req.shouldKeepAlive && !head.shouldKeepAlive && !req.upgradeOrConnect) req.shouldKeepAlive = false;
	req.res = res;
	res.req = req;
	res.on("end", responseOnEnd);
	req.on("finish", requestOnFinish);
	socket.on("timeout", responseOnTimeout);
	if (req.aborted || !req.emit("response", res)) res._dump();
	if (req.method === "HEAD") return SKIP_BODY;
	if (status === 304) {
		res.complete = true;
		return SKIP_BODY;
	}
	return BODY;
}

function responseOnTimeout(this: Dynamic): void {
	const req = this._httpMessage;
	if (!req) return;
	const res = req.res;
	if (!res) return;
	res.emit("timeout");
}

function responseOnEnd(this: IncomingMessage): void {
	const req: ClientRequest = this.req;
	const socket = req.socket;
	if (socket) {
		if (req.timeoutCb) socket.removeListener("timeout", req.timeoutCb);
		socket.removeListener("timeout", responseOnTimeout);
	}
	req._ended = true;
	if (!req.shouldKeepAlive) {
		if (socket.writable) {
			if (typeof socket.destroySoon === "function") socket.destroySoon();
			else socket.end();
		}
	} else if (req.writableFinished && !this.aborted) {
		responseKeepAlive(req);
	}
}

function requestOnFinish(this: ClientRequest): void {
	if (this.shouldKeepAlive && this._ended) responseKeepAlive(this);
}

function emitFreeNT(req: ClientRequest): void {
	req._closed = true;
	req.emit("close");
	if (req.socket) req.socket.emit("free");
}

function responseKeepAlive(req: ClientRequest): void {
	const socket = req.socket;
	socket.removeListener("close", socketCloseListener);
	socket.removeListener("error", socketErrorListener);
	socket.removeListener("data", socketOnData);
	socket.removeListener("end", socketOnEnd);
	socket.once("error", freeSocketErrorListener);
	nextTick(emitFreeNT, req);
	req.destroyed = true;
}

export function request(url: Dynamic, options?: Dynamic, cb?: Dynamic): ClientRequest {
	return new ClientRequest(url, options, cb);
}

export function get(url: Dynamic, options?: Dynamic, cb?: Dynamic): ClientRequest {
	const req = request(url, options, cb);
	req.end();
	return req;
}

export function setMaxIdleHTTPParsers(max: number): void {
	if (typeof max !== "number" || !Number.isInteger(max) || max < 1) throw invalidArgValue("max", max);
	maxIdleHTTPParsers = max;
	if (idleClientParsers.length > max) idleClientParsers.length = max;
	if (idleServerParsers.length > max) idleServerParsers.length = max;
}

export function _connectionListener(this: Server, socket: Dynamic): void {
	_connectionListenerInternal(this, socket);
}

const exported: Dynamic = {
	_connectionListener,
	METHODS,
	STATUS_CODES,
	Agent,
	ClientRequest,
	IncomingMessage,
	OutgoingMessage,
	Server,
	ServerResponse,
	createServer,
	validateHeaderName,
	validateHeaderValue,
	get,
	request,
	setMaxIdleHTTPParsers,
	maxHeaderSize,
};
Object.defineProperty(exported, "globalAgent", {
	configurable: true,
	enumerable: true,
	get: () => globalAgent,
	set: (value: Agent) => {
		globalAgent = value;
	},
});

export default exported;
