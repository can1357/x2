// internal:http — the cold paths of the native node:http (internal:node/http, ADR 0200).
//
// Ported from Node.js lib/_http_common.js, lib/_http_outgoing.js, lib/_http_server.js,
// lib/_http_client.js, lib/_http_agent.js, lib/internal/http.js and lib/internal/url.js.
// The natives call these for Node's coded errors, URL options, abort signals, `setHeaders`,
// `writeInformation`/`writeEarlyHints`, and the `UpgradeStream` of an upgrade whose request
// body is still arriving.
//
// Copyright Joyent, Inc. and other Node contributors.
//
// Permission is hereby granted, free of charge, to any person obtaining a
// copy of this software and associated documentation files (the
// "Software"), to deal in the Software without restriction, including
// without limitation the rights to use, copy, modify, merge, publish,
// distribute, sublicense, and/or sell copies of the Software, and to permit
// persons to whom the Software is furnished to do so, subject to the
// following conditions:
//
// The above copyright notice and this permission notice shall be included
// in all copies or substantial portions of the Software.
//
// THE SOFTWARE IS PROVIDED "AS IS", WITHOUT WARRANTY OF ANY KIND, EXPRESS
// OR IMPLIED, INCLUDING BUT NOT LIMITED TO THE WARRANTIES OF
// MERCHANTABILITY, FITNESS FOR A PARTICULAR PURPOSE AND NONINFRINGEMENT. IN
// NO EVENT SHALL THE AUTHORS OR COPYRIGHT HOLDERS BE LIABLE FOR ANY CLAIM,
// DAMAGES OR OTHER LIABILITY, WHETHER IN AN ACTION OF CONTRACT, TORT OR
// OTHERWISE, ARISING FROM, OUT OF OR IN CONNECTION WITH THE SOFTWARE OR THE
// USE OR OTHER DEALINGS IN THE SOFTWARE.

import { codedError, invalidArgType, invalidArgValue, methodNotImplemented, outOfRange } from "internal:errors";
import { format } from "internal:util/inspect";
import { validateInteger, validateNumber, validateObject } from "internal:validators";
import { Buffer } from "node:buffer";
import * as net from "node:net";
import { Duplex, addAbortSignal as streamAddAbortSignal } from "node:stream";
import { URL, urlToHttpOptions as toHttpOptions } from "node:url";
import { STATUS_CODES } from "internal:node/http";

// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Node's coded HTTP errors, by code, from the arguments the natives pass. */
export function httpError(code: string, a?: Dynamic, b?: Dynamic, c?: Dynamic): Error {
	switch (code) {
		case "ERR_INVALID_HTTP_TOKEN":
			return codedError(code, `${a} must be a valid HTTP token ["${b}"]`, TypeError);
		case "ERR_HTTP_INVALID_HEADER_VALUE":
			return codedError(code, `Invalid value "${a}" for header "${b}"`, TypeError);
		case "ERR_INVALID_CHAR":
			return codedError(code, `Invalid character in ${a}${b === undefined ? "" : ` ["${b}"]`}`, TypeError);
		case "ERR_HTTP_HEADERS_SENT":
			return codedError(code, `Cannot ${a} headers after they are sent to the client`);
		case "ERR_METHOD_NOT_IMPLEMENTED":
			return methodNotImplemented(a);
		case "ERR_STREAM_CANNOT_PIPE":
			return codedError(code, "Cannot pipe, not readable");
		case "ERR_INVALID_ARG_VALUE":
			return invalidArgValue(a, b);
		case "ERR_HTTP_TRAILER_INVALID":
			return codedError(code, "Trailers are invalid with this transfer encoding");
		case "ERR_STREAM_NULL_VALUES":
			return codedError(code, "May not write null values to stream", TypeError);
		case "ERR_INVALID_ARG_TYPE_CHUNK":
			return invalidArgType(a, ["string", "Buffer", "Uint8Array"], b);
		case "ERR_INVALID_ARG_TYPE_AGENT":
			return invalidArgType(a, ["Agent-like Object", "undefined", "false"], b);
		case "ERR_INVALID_ARG_TYPE_HOST":
			return invalidArgType(a, ["string", "undefined", "null"], b);
		case "ERR_STREAM_WRITE_AFTER_END":
			return codedError(code, "write after end");
		case "ERR_STREAM_DESTROYED":
			return codedError(code, `Cannot call ${a} after a stream was destroyed`);
		case "ERR_HTTP_CONTENT_LENGTH_MISMATCH":
			return codedError(code, `Response body's content-length of ${a} byte(s) does not match the content-length of ${b} byte(s) set in header`);
		case "ERR_HTTP_BODY_NOT_ALLOWED":
			return codedError(code, "Adding content for this request method or response status is not allowed.");
		case "ERR_STREAM_ALREADY_FINISHED":
			return codedError(code, `Cannot call ${a} after a stream was finished`);
		case "ERR_HTTP_SOCKET_ASSIGNED":
			return codedError(code, "ServerResponse has an already assigned socket");
		case "ERR_HTTP_INVALID_STATUS_CODE":
			return codedError(code, format("Invalid status code: %s", a), RangeError);
		case "ERR_OUT_OF_RANGE":
			return outOfRange(a, b, c);
		case "ERR_HTTP_SOCKET_ENCODING":
			return codedError(code, "Changing the socket encoding is not allowed per RFC7230 Section 3.");
		case "ERR_HTTP_REQUEST_TIMEOUT":
			return codedError(code, "Request timeout");
		case "ERR_INVALID_PROTOCOL":
			return codedError(code, `Protocol "${a}" not supported. Expected "${b}"`, TypeError);
		case "ERR_UNESCAPED_CHARACTERS":
			return codedError(code, `${a} contains unescaped characters`, TypeError);
		default:
			return codedError(code, code);
	}
}

/** Node's `ConnResetException`: an `ECONNRESET` error. */
export function connResetException(message: string): Error {
	const error: Dynamic = new Error(message);
	error.code = "ECONNRESET";
	return error;
}

/** The parser's error: `Parse Error: <reason>` with `bytesParsed`, `code` and `reason`. */
export function parseError(code: string, reason: string, bytesParsed: number): Error {
	const error: Dynamic = new Error(`Parse Error: ${reason}`);
	error.bytesParsed = bytesParsed;
	error.code = code;
	error.reason = reason;
	return error;
}

/** `Buffer.concat([a, b])`: bytes of a head split across reads. */
export function concatBuffers(a: Buffer, b: Buffer): Buffer {
	return Buffer.concat([a, b]);
}

/** `Buffer.from(text, 'latin1')`. */
export function latin1Buffer(text: string): Buffer {
	return Buffer.from(text, "latin1");
}

/** `Buffer.byteLength(chunk, encoding)` or a view's `byteLength`. */
export function byteLength(chunk: Dynamic, encoding: Dynamic): number {
	return typeof chunk === "string" ? Buffer.byteLength(chunk, encoding || undefined) : chunk.byteLength;
}

/** `OutgoingMessage.prototype.setHeaders(headers)` from a `Headers` or a `Map`. */
export function setHeaders(msg: Dynamic, headers: Dynamic): void {
	if (!headers || Array.isArray(headers) || typeof headers.keys !== "function" || typeof headers.get !== "function") {
		throw invalidArgType("headers", ["Headers", "Map"], headers);
	}
	let cookies: Dynamic[] | null = null;
	for (const { 0: key, 1: value } of headers) {
		if (key === "set-cookie") {
			cookies ??= [];
			if (Array.isArray(value)) cookies.push(...value);
			else cookies.push(value);
			continue;
		}
		msg.setHeader(key, value);
	}
	if (cookies != null) msg.setHeader("set-cookie", cookies);
}

/** Node's `parseUniqueHeadersOption(headers)`. */
export function uniqueHeaders(headers: string[]): Set<string> {
	const unique = new Set<string>();
	for (let i = 0; i < headers.length; i++) unique.add(headers[i].toLowerCase());
	return unique;
}

function processInformationHeader(res: Dynamic, name: string, value: Dynamic): string {
	validateHeaderName(name);
	validateHeaderValue(name, value);
	return `${name}: ${value}\r\n`;
}

function validateHeaderName(name: Dynamic): void {
	if (typeof name !== "string" || !name || !/^[\^_`a-zA-Z\-0-9!#$%&'*+.|~]+$/.test(name)) {
		throw httpError("ERR_INVALID_HTTP_TOKEN", "Header name", name);
	}
}

function validateHeaderValue(name: string, value: Dynamic): void {
	if (value === undefined) throw httpError("ERR_HTTP_INVALID_HEADER_VALUE", value, name);
	if (/[^\t\x20-\x7e\x80-\xff]/.test(value)) throw httpError("ERR_INVALID_CHAR", "header content", name);
}

/** `ServerResponse.prototype.writeInformation(statusCode, headers, cb)`. */
export function writeInformation(res: Dynamic, statusCode: number, headers: Dynamic, cb: Dynamic): boolean {
	if (res._header) throw httpError("ERR_HTTP_HEADERS_SENT", "write");
	validateInteger(statusCode, "statusCode", 100, 199);
	if (statusCode === 101) throw httpError("ERR_HTTP_INVALID_STATUS_CODE", statusCode);
	const statusMessage = STATUS_CODES[statusCode] || "unknown";
	let head = `HTTP/1.1 ${statusCode} ${statusMessage}\r\n`;
	if (headers !== undefined && headers !== null) {
		if (Array.isArray(headers)) {
			if (headers.length && Array.isArray(headers[0])) {
				for (let i = 0; i < headers.length; i++) head += processInformationHeader(res, headers[i][0], headers[i][1]);
			} else {
				if (headers.length % 2 !== 0) throw invalidArgValue("headers", headers);
				for (let i = 0; i < headers.length; i += 2) head += processInformationHeader(res, headers[i], headers[i + 1]);
			}
		} else {
			validateObject(headers, "headers");
			for (const key in headers) {
				if (Object.hasOwn(headers, key)) head += processInformationHeader(res, key, headers[key]);
			}
		}
	}
	head += "\r\n";
	return res._writeRaw(head, "ascii", cb);
}

const space = /\s/;

/** Whether `value` has Node's link format, `/^(?:<[^>\r\n]*>)(?:\s*;\s*[^;"\s]+(?:=(")?[^;"\s]*\1)?)*$/`,
 * checked in one pass (the expression backtracks exponentially on a bad tail). */
function isLinkValue(value: string): boolean {
	const end = value.length;
	const close = value.indexOf(">");
	if (value[0] !== "<" || close < 0 || /[\r\n]/.test(value.slice(1, close))) return false;
	const plain = (at: number): boolean => at < end && value[at] !== ";" && value[at] !== '"' && !space.test(value[at]);
	let at = close + 1;
	while (at < end) {
		while (at < end && space.test(value[at])) at++;
		if (value[at] !== ";") return false;
		at++;
		while (at < end && space.test(value[at])) at++;
		const start = at;
		while (plain(at)) at++;
		if (at === start) return false;
		if (value[at] === '"') {
			if (at - start < 2 || value[at - 1] !== "=") return false;
			at++;
			while (plain(at)) at++;
			if (value[at] !== '"') return false;
			at++;
		}
	}
	return true;
}

function validateLinkHeaderFormat(value: string, name: string): void {
	if (typeof value === "undefined" || !isLinkValue(String(value))) {
		throw invalidArgValue(name, value, 'must be an array or string of format "</styles.css>; rel=preload; as=style"');
	}
}

function validateLinkHeaderValue(hints: Dynamic): string {
	if (typeof hints === "string") {
		validateLinkHeaderFormat(hints, "hints");
		return hints;
	}
	if (Array.isArray(hints)) {
		const link = hints.join(", ");
		for (const hint of hints) validateLinkHeaderFormat(hint, "hints");
		return link;
	}
	throw invalidArgValue("hints", hints, 'must be an array or string of format "</styles.css>; rel=preload; as=style"');
}

/** `ServerResponse.prototype.writeEarlyHints(hints, cb)`. */
export function writeEarlyHints(res: Dynamic, hints: Dynamic, cb: Dynamic): void {
	validateObject(hints, "hints");
	if (hints.link === null || hints.link === undefined) return;
	const link = validateLinkHeaderValue(hints.link);
	if (link.length === 0) return;
	if (/[^\t\x20-\x7e\x80-\xff]/.test(link)) throw httpError("ERR_INVALID_CHAR", "header content", "Link");
	const headers: Dynamic = { __proto__: null, Link: link };
	for (const key in hints) {
		if (key !== "link" && Object.hasOwn(hints, key)) headers[key] = hints[key];
	}
	res.writeInformation(103, headers, cb);
}

/** `IncomingMessage.prototype.signal` on first use, stored under `key`: aborted when the message closes. */
export function incomingSignal(msg: Dynamic, key: symbol): AbortSignal {
	const ac = new AbortController();
	msg[key] = ac;
	if (msg.destroyed) ac.abort();
	else msg.once("close", () => ac.abort());
	return ac.signal;
}

/** `Server.prototype[Symbol.asyncDispose]`. */
export function asyncDispose(server: Dynamic): Promise<void> {
	const { promise, resolve, reject } = Promise.withResolvers<void>();
	server.close((err: Dynamic) => (err ? reject(err) : resolve()));
	return promise;
}

/** Node's `getTimerDuration(msecs, name)`. */
export function timerDuration(msecs: Dynamic, name: string): number {
	validateNumber(msecs, name);
	if (msecs < 0 || !Number.isFinite(msecs)) throw outOfRange(name, "a non-negative finite number", msecs);
	if (msecs > 2 ** 31 - 1) {
		process.emitWarning(`${msecs} does not fit into a 32-bit signed integer.\nTimer duration was truncated to ${2 ** 31 - 1}.`, "TimeoutOverflowWarning");
		return 2 ** 31 - 1;
	}
	return msecs;
}

/** `addAbortSignal(signal, req)` of node:stream. */
export function addAbortSignal(signal: Dynamic, req: Dynamic): void {
	streamAddAbortSignal(signal, req);
}

/** `urlToHttpOptions(new URL(input))`. */
export function urlOptions(input: string): Dynamic {
	return toHttpOptions(new URL(input));
}

/** `urlToHttpOptions(url)`. */
export function urlToHttpOptions(url: Dynamic): Dynamic {
	return toHttpOptions(url);
}

/** Node's `calculateServerName(options, req)` for the host and the request's `Host` header. */
export function serverName(host: Dynamic, hostHeader: Dynamic): string {
	let servername = host;
	if (hostHeader) {
		if (typeof hostHeader !== "string") throw invalidArgType("options.headers.host", "string", hostHeader);
		if (hostHeader[0] === "[") {
			const index = hostHeader.indexOf("]");
			servername = index === -1 ? hostHeader : hostHeader.substring(1, index);
		} else {
			servername = hostHeader.split(":", 1)[0];
		}
	}
	if (net.isIP(servername)) servername = "";
	return servername;
}

const kSocket = Symbol("kSocket");
const kIncomingMessage = Symbol("IncomingMessage");

/** Node's `UpgradeStream`: the socket of an upgrade whose request body is still being read. */
class UpgradeStream extends Duplex {
	[kSocket]: Dynamic;
	[kIncomingMessage]: Dynamic;

	constructor(socket: Dynamic, req: Dynamic) {
		super({ allowHalfOpen: socket.allowHalfOpen });
		this[kSocket] = socket;
		this[kIncomingMessage] = req;
		socket.on("error", (err: Error) => this.destroy(err));
		socket.on("close", () => this.destroy());
		this.on("close", () => socket.destroy());
		socket.on("end", () => {
			this.push(null);
			if (this.readableLength === 0) this.resume();
		});
	}

	requestBodyCompleted(upgradeHead: Dynamic): void {
		this[kIncomingMessage] = null;
		if (upgradeHead?.length > 0) {
			if (!this.push(upgradeHead)) this[kSocket].pause();
		}
		this[kSocket].on("data", (data: Dynamic) => {
			if (!this.push(data)) this[kSocket].pause();
		});
	}

	_read(): void {
		this[kIncomingMessage]?.resume();
		this[kSocket].resume();
	}

	_final(callback: Dynamic): void {
		this[kSocket].end(callback);
	}

	_write(chunk: Dynamic, encoding: Dynamic, callback: Dynamic): void {
		this[kSocket].write(chunk, encoding, callback);
	}

	_destroy(err: Dynamic, callback: Dynamic): void {
		this[kSocket].destroy(err);
		callback(err);
	}
}

/** A new `UpgradeStream` over `socket` for `req`. */
export function upgradeStream(socket: Dynamic, req: Dynamic): Duplex {
	return new UpgradeStream(socket, req);
}

/** The `startPerf` context of a client request's `'http'` entry (Node's `ClientRequest.prototype._finish`). */
export function clientPerfContext(req: Dynamic): Dynamic {
	return {
		type: "http",
		name: "HttpClient",
		detail: {
			req: {
				method: req.method,
				url: `${req.protocol}//${req.host}${req.path}`,
				headers: typeof req.getHeaders === "function" ? req.getHeaders() : {},
			},
		},
	};
}

/** The `stopPerf` context of a client request's `'http'` entry: its response. */
export function responsePerfDetail(res: Dynamic): Dynamic {
	return { detail: { res: { statusCode: res.statusCode, statusMessage: res.statusMessage, headers: res.headers } } };
}

/** The `startPerf` context of a server response's `'http'` entry (Node's `ServerResponse`). */
export function serverPerfContext(req: Dynamic): Dynamic {
	return { type: "http", name: "HttpRequest", detail: { req: { method: req.method, url: req.url, headers: req.headers } } };
}

/** The `stopPerf` context of a server response's `'http'` entry. */
export function serverResponsePerfDetail(res: Dynamic): Dynamic {
	const headers = typeof res.getHeaders === "function" ? res.getHeaders() : {};
	return { detail: { res: { statusCode: res.statusCode, statusMessage: res.statusMessage, headers } } };
}
