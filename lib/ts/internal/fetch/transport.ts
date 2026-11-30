// Fetch over the same HTTP parser, socket reactor and verified TLS client as node:http(s).
import { codedError } from "internal:errors";
import { BodyInternal } from "internal:fetch/body";
import { requestBodyKind, requestBodyLength, requestBodyReplay, requestForFetch } from "internal:fetch/request";
import { Response, responseInternal } from "internal:fetch/response";
import { type Format, decompressBytes } from "internal:webstreams/compression";
import { ReadableStream, type ReadableByteStreamController, readableInternal } from "internal:webstreams/readable";
import { type Dynamic, concatBytes } from "internal:webstreams/util";
import { request as httpRequest, type IncomingMessage } from "node:http";
import type * as HTTPS from "node:https";
import * as natives from "internal:modules";
import { isIP } from "node:net";
import { URL } from "node:url";
import { SafeSetOf } from "internal:primordials";

// Loading node:https (node:tls) opens the system CA store and Python's `ssl`; plain HTTP
// needs neither.
let httpsModule: typeof HTTPS | undefined;

const redirectStatuses = SafeSetOf([301, 302, 303, 307, 308]);
const bodyHeaders = ["content-encoding", "content-language", "content-location", "content-type", "content-length", "transfer-encoding"];
const credentialHeaders = ["authorization", "proxy-authorization", "cookie", "cookie2", "www-authenticate", "x-api-key", "api-key", "x-goog-api-key", "x-amz-security-token", "host"];

function httpURL(input: string, base?: URL): URL {
	const url = new URL(input, base);
	if (url.protocol !== "http:" && url.protocol !== "https:") throw new TypeError(`Unsupported fetch protocol: ${url.protocol}`);
	if (url.username || url.password) throw new TypeError("Request URLs must not contain credentials");
	return url;
}

// Only pass through options the TLS implementation actually honors. In particular, never
// use an arbitrary option bag as http.request options: it could replace the host or socket.
function tlsOptions(input: Dynamic): Dynamic {
	const options: Dynamic = {};
	if (input == null) return options;
	if (typeof input !== "object") throw new TypeError("fetch tls must be an options object");
	for (const name in input) {
		if (!Object.hasOwn(input, name)) continue;
		switch (name) {
			case "serverName": case "servername": options.servername = input[name]; break;
			case "ca": case "cert": case "key": case "passphrase": case "ciphers": case "minVersion": case "maxVersion":
			case "rejectUnauthorized": case "checkServerIdentity": options[name] = input[name]; break;
			default: throw new TypeError(`Unsupported fetch TLS option: ${name}`);
		}
	}
	return options;
}

/** Supported content codings in decoding order. One unknown coding disables the entire chain. */
function decodeFormats(encoding: string | null): Format[] | null {
	if (encoding === null) return null;
	const tokens = encoding.toLowerCase().split(",");
	const formats: Format[] = [];
	for (let i = tokens.length - 1; i >= 0; i--) {
		const token = tokens[i].trim();
		if (token === "br") formats.push("brotli");
		else if (token === "x-gzip") formats.push("gzip");
		else if (token === "gzip" || token === "deflate" || token === "zstd") formats.push(token);
		else return null;
	}
	return formats;
}

/** One HTTP exchange. Keep the signal connected after headers: abort must error pending body reads as well. */
function exchange(url: URL, options: Dynamic, body: Dynamic, signal: Dynamic, redirected: boolean, decompress: boolean): Promise<Response> {
	const { promise, resolve, reject } = Promise.withResolvers<Response>();
	const request = url.protocol === "https:" ? (httpsModule ??= natives.builtin("node:https")).request : httpRequest;
	const out = request(url, options);
	let reader: Dynamic;
	let wakeDrain: (() => void) | undefined;
	type Sink = { close(): void; error(reason: unknown): void };
	let sink: Sink | undefined;
	let stopReason: unknown;
	let received = false;
	let stopped = false;
	let responseEnded = false;
	let uploadEnded = body === null;

	function cleanup(): void {
		if (stopped || (responseEnded && uploadEnded)) signal.removeEventListener("abort", abort);
	}
	function stopUpload(reason: unknown): void {
		if (reader) reader.cancel(reason).catch(() => {});
		if (wakeDrain) {
			out.off("drain", wakeDrain);
			wakeDrain();
		}
	}
	function stop(reason: unknown): void {
		if (stopped) return;
		stopped = true;
		cleanup();
		stopReason = reason;
		sink?.error(reason);
		sink = undefined;
		stopUpload(reason);
		out.destroy();
		reject(reason);
	}
	function abort(): void { stop(signal.reason); }
	function networkError(cause: unknown): void { stop(new TypeError("fetch failed", { cause })); }

	// Headers can precede a consumer by arbitrarily long. Replay any terminal event to it.
	function attach(target: Sink): boolean {
		if (stopped) target.error(stopReason);
		else if (responseEnded) target.close();
		else {
			sink = target;
			return true;
		}
		return false;
	}

	function response(incoming: IncomingMessage): void {
		received = true;
		incoming.on("error", networkError);
		incoming.once("end", () => {
			responseEnded = true;
			cleanup();
			sink?.close();
			sink = undefined;
		});
		const status = incoming.statusCode as number;
		const result = new Response();
		const record = responseInternal(result)!;
		record.status = status;
		record.statusText = incoming.statusMessage ?? "";
		record.url = url.href;
		record.redirected = redirected;
		const raw = incoming.rawHeaders;
		for (let i = 0; i < raw.length; i += 2) record.headerList.append(raw[i].toLowerCase(), raw[i + 1]);
		if (options.method === "HEAD" || status === 204 || status === 205 || status === 304) {
			incoming.resume();
		} else {
			// Until a consumer chooses a representation, IncomingMessage's own high-water mark
			// bounds buffering. Never attach a flowing data listener merely to resolve headers.
			incoming.pause();
			const formats = decompress ? decodeFormats(record.headerList.get("content-encoding")) : null;
			record.body = new BodyInternal({
				kind: "network",
				openStream() {
					let stream = new ReadableStream({
						type: "bytes",
						start(controller: ReadableByteStreamController) {
							if (!attach({
								close() { controller.close(); controller.byobRequest?.respond(0); },
								error(reason) { controller.error(reason); },
							})) return;
							incoming.on("data", (chunk: Uint8Array) => {
								incoming.pause();
								// A byte controller transfers its input; never detach the parser's slab.
								if (!stopped) controller.enqueue(new Uint8Array(chunk));
							});
						},
						pull() { incoming.resume(); },
						cancel(reason: unknown) { stop(reason); },
					});
					if (formats) for (const format of formats) stream = stream.pipeThrough(new DecompressionStream(format));
					return readableInternal(stream)!;
				},
				read() {
					const chunks: Uint8Array[] = [];
					let size = 0;
					function collect(chunk: Uint8Array): void {
						chunks.push(chunk);
						size += chunk.byteLength;
					}
					const done = Promise.withResolvers<{ bytes: Uint8Array; shared: boolean }>();
					if (attach({
						close() {
							incoming.off("data", collect);
							try {
								if (formats === null && chunks.length === 1) {
									// .text() can decode the slab directly. Give Body a plain byte view:
									// Buffer.slice() would alias the slab in .bytes() or a FormData file.
									const chunk = chunks[0];
									done.resolve({ bytes: new Uint8Array(chunk.buffer, chunk.byteOffset, chunk.byteLength), shared: true });
								} else {
									let bytes = concatBytes(chunks, size, true);
									if (formats) for (const format of formats) bytes = decompressBytes(format, bytes);
									done.resolve({ bytes, shared: false });
								}
							} catch (error) { done.reject(error); }
						},
						error(reason) {
							incoming.off("data", collect);
							done.reject(reason);
						},
					})) {
						incoming.on("data", collect);
						incoming.resume();
					}
					return done.promise;
				},
			}, null, null, null);
		}
		resolve(result);
	}

	async function upload(): Promise<void> {
		reader = body.getReader();
		try {
			out.useChunkedEncodingByDefault = true; // DELETE and OPTIONS may also carry a fetch body.
			out.strictContentLength = true;
			out.flushHeaders();
			while (!stopped && !out.destroyed) {
				const { value, done } = await reader.read();
				if (stopped || out.destroyed) return;
				if (done) break;
				if (!(value instanceof Uint8Array)) throw new TypeError("Request stream must produce Uint8Array chunks");
				if (value.byteLength && !out.write(value)) {
					const drain = Promise.withResolvers<void>();
					wakeDrain = drain.resolve;
					out.once("drain", drain.resolve);
					await drain.promise;
					wakeDrain = undefined;
				}
			}
			if (!stopped && !out.destroyed) out.end();
		} catch (error) {
			stop(error);
		} finally {
			reader.releaseLock();
			reader = undefined;
			uploadEnded = true;
			cleanup();
		}
	}

	out.on("error", networkError);
	out.once("response", (incoming: IncomingMessage) => {
		try { response(incoming); } catch (error) { stop(error); }
	});
	out.once("close", () => {
		if (!received) networkError(new Error("Connection closed before response headers"));
		else if (!uploadEnded) stopUpload(new Error("Connection closed during upload"));
	});
	signal.addEventListener("abort", abort, { once: true });
	if (signal.aborted) abort();
	else if (body !== null) upload().catch(stop);
	else {
		try { out.end(); } catch (error) { stop(error); }
	}
	return promise;
}


// Bun also accepts an options object with a `url` as the first argument.
function option(input: Dynamic, init: Dynamic, key: string): Dynamic {
	const value = init?.[key];
	return value === undefined ? input?.[key] : value;
}

export async function fetch(input: Dynamic, init: Dynamic = undefined): Promise<Response> {
	const proxy = option(input, init, "proxy");
	if (proxy != null && proxy !== "") throw new TypeError("fetch proxy routing is not supported");
	if (option(input, init, "dispatcher") != null || option(input, init, "agent") != null || option(input, init, "unix") != null) {
		throw new TypeError("Unsupported custom fetch transport");
	}
	const request = requestForFetch(input, init);
	const signal = request.signal;
	if (signal.aborted) throw signal.reason;
	let url = httpURL(request.url);
	let method = request.method;
	let kind = requestBodyKind(request);
	const length = requestBodyLength(request);
	if (kind !== "none" && length !== 0 && (method === "GET" || method === "HEAD")) {
		throw codedError("ERR_INVALID_ARG_VALUE", "fetch() request with GET/HEAD method cannot have body.", TypeError);
	}
	if (request.bodyUsed) throw new TypeError("Request body has already been used");
	const tls = tlsOptions(option(input, init, "tls"));
	const headers = Object.create(null);
	request.headers.forEach((value: string, name: string) => { headers[name] = value; });
	if (request.headers.has("set-cookie")) headers["set-cookie"] = request.headers.getSetCookie();
	const decompress = option(input, init, "decompress") !== false;
	headers.accept ??= "*/*";
	headers["user-agent"] ??= `Bun/${Bun.version}`;
	headers["accept-encoding"] ??= decompress ? "gzip, deflate, br, zstd" : "identity";
	if (headers["transfer-encoding"] !== undefined) {
		if (headers["transfer-encoding"].toLowerCase() !== "chunked" || headers["content-length"] !== undefined) throw new TypeError("Invalid request framing");
	} else if (headers["content-length"] !== undefined) {
		const field = headers["content-length"];
		if (!/^\d+$/.test(field) || !Number.isSafeInteger(+field) || (length !== undefined && +field !== length)) throw new TypeError("Invalid request content-length");
	} else if (length !== undefined && (kind !== "none" || method === "POST" || method === "PUT" || method === "PATCH")) {
		headers["content-length"] = String(length);
	}
	for (let hops = 0; ; hops++) {
		if (signal.aborted) throw signal.reason;
		let options: Dynamic = { method, headers };
		if (url.protocol === "https:") {
			const host = url.hostname.replace(/^\[|\]$/g, "");
			options = { ...tls, ...options, servername: tls.servername ?? (isIP(host) ? "" : host) };
		}
		const body = kind === "none" ? null : hops === 0 ? request.body : requestBodyReplay(request);
		if (body?.locked) throw new TypeError("Request body is locked");
		const response = await exchange(url, options, body, signal, hops !== 0, decompress);
		if (!redirectStatuses.has(response.status) || request.redirect === "manual") return response;
		const location = response.headers.get("location");
		if (location === null && request.redirect !== "error") return response;
		if (response.body !== null) await response.body.cancel();
		if (request.redirect === "error") throw new TypeError("Unexpected redirect");
		if (hops === 20) throw new TypeError("Too many redirects");
		const next = httpURL(location!, url);
		if (url.origin !== next.origin) {
			for (const name of credentialHeaders) delete headers[name];
			// Client certificates and an SNI override identify the original destination only.
			delete tls.cert;
			delete tls.key;
			delete tls.passphrase;
			delete tls.servername;
		}
		if (((response.status === 301 || response.status === 302) && method === "POST") || (response.status === 303 && method !== "GET" && method !== "HEAD")) {
			method = "GET";
			kind = "none";
			for (const name of bodyHeaders) delete headers[name];
		} else if (kind === "stream") {
			throw new TypeError("Cannot replay a streaming request body across a redirect");
		}
		url = next;
	}
}
