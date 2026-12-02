// internal:bun/serve — `Bun.serve` (src/runtime/server/server.zig at bun-v1.4.4) over
// node:http's HTTP/1.1 server on the host reactor.
//
// `Bun.serve(options)` binds at once (a busy port throws "Failed to start server. Is port N
// in use?") and returns a `Server`. Each request becomes a `Request` (its URL from the Host
// header, its body streamed from the connection, its `signal` aborted when the client goes
// away) passed to `fetch(request, server)`; the `Response` it gives (or resolves to) is
// written back: an in-memory body with `Content-Length`, a stream chunk by chunk as it is
// produced, waiting for the socket to drain. A throwing handler goes to `error(error)` when
// given, else the error is logged and the client gets 500 "Something went wrong!"; a handler
// that gives no `Response` is logged and answered with 204. Both are Bun's production
// answers, in development mode too: x2 serves no HTML error page.
//
// `idleTimeout` (seconds, default 10, 0 for none) closes a connection idle that long;
// `server.timeout(request, seconds)` sets it for one request's connection.
// Not here: `websocket` (WebSocket upgrades; `upgrade` never upgrades), `routes`, `static`,
// `tls`, `maxRequestBodySize` and `reusePort`/`ipv6Only`.

import * as native from "internal:net";
import type * as FetchBody from "internal:fetch/body";
import type * as FetchResponse from "internal:fetch/response";
import { codedError, invalidArgType, lookupErrorCode, uvErrmapGet } from "internal:errors";
import { Buffer } from "node:buffer";
import type * as Http from "node:http";
import * as natives from "internal:modules";
import type * as Stream from "node:stream";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

type FetchHandler = (this: Server, request: Request, server: Server) => unknown;
type ErrorHandler = (this: Server, error: unknown) => unknown;

const BACKLOG = 511;
// Loaded with the first exchange: `Bun` itself needs neither streams nor the Fetch internals.
let streamModule: typeof Stream.default | undefined;
let responseModule: typeof FetchResponse | undefined;
let bodyModule: typeof FetchBody.default | undefined;
const DEFAULT_IDLE_TIMEOUT_S = 10;
/** The connection a served `Request` arrived on, for `requestIP` and `timeout`. */
const kSocket = Symbol("Bun.serve socket");

/** The listening address: `fd` (a bound descriptor or `-errno`) and what `hostname`/`url` show. */
function bind(hostname: string | undefined, port: number): { fd: number; shown: string } {
	if (hostname === undefined) {
		// Bun's default: every interface, IPv6 and IPv4 when the system allows it.
		let fd = native.listen("::", port, BACKLOG, false);
		if (fd < 0) fd = native.listen("0.0.0.0", port, BACKLOG, false);
		return { fd, shown: "localhost" };
	}
	const found = native.lookupSync(hostname, 0, 0);
	if (typeof found === "number" || found.length === 0) {
		throw codedError(typeof found === "number" ? lookupErrorCode(found) : "ENOTFOUND", `Failed to start server. Could not resolve hostname: ${hostname}`);
	}
	return { fd: native.listen(found[0][0], port, BACKLOG, false), shown: hostname };
}

/** The error a failed bind throws, as Bun words it. */
function listenError(errno: number, port: number, where: string): Error {
	const [code] = uvErrmapGet(errno);
	const message = code === "EADDRINUSE" ? `Failed to start server. Is port ${port} in use?` : `Failed to start server: ${code} (${where})`;
	const err: Dynamic = codedError(code, message);
	err.syscall = "listen";
	err.errno = 0;
	return err;
}

/** The port `Bun.serve` binds without a `port` option: `$BUN_PORT`, `$PORT`, `$NODE_PORT`, else 3000. */
function defaultPort(): number {
	const env = process.env;
	return Number(env.BUN_PORT ?? env.PORT ?? env.NODE_PORT ?? 3000);
}

/** What `Bun.serve` returns: the listening HTTP server. */
export class Server {
	readonly #http: Dynamic;
	#fetch!: FetchHandler;
	#error: ErrorHandler | undefined;
	#pending = 0;
	/** The `id` option, or `""`. */
	readonly id: string;
	/** Whether Bun would serve development error pages (`development`, else unless `NODE_ENV` is production). */
	readonly development: boolean;
	/** The `hostname` option (`localhost` without one); `undefined` on a Unix socket. */
	readonly hostname: string | undefined;
	/** The bound TCP port; `undefined` on a Unix socket. */
	readonly port: number | undefined;
	/** `http://hostname:port/`, or `unix://path`. */
	readonly url: URL;

	constructor(options: Dynamic) {
		if (options === null || typeof options !== "object") throw invalidArgType("options", "object", options);
		for (const unsupported of ["websocket", "routes", "static", "tls"]) {
			if (options[unsupported] != null) throw codedError("ERR_NOT_IMPLEMENTED", `Bun.serve: the \`${unsupported}\` option is not supported by x2`);
		}
		this.#setHandlers(options);
		this.id = options.id == null ? "" : String(options.id);
		this.development = options.development == null ? process.env.NODE_ENV !== "production" : !!options.development;
		// `node:http` loads with the first server, not with `Bun`.
		const server: Dynamic = (natives.builtin("node:http") as typeof Http.default).createServer({ requireHostHeader: false, requestTimeout: 0 }, (req: Dynamic, res: Dynamic) => {
			void this.#respond(req, res);
		});
		this.#http = server;
		const idle = options.idleTimeout ?? DEFAULT_IDLE_TIMEOUT_S;
		if (typeof idle !== "number" || !(idle >= 0)) throw invalidArgType("options.idleTimeout", "number", idle);
		server.setTimeout(idle * 1000);
		if (idle > 0) server.keepAliveTimeout = idle * 1000;
		if (options.unix != null) {
			const path = String(options.unix);
			const fd = native.listenUnix(path, BACKLOG);
			if (fd < 0) throw listenError(-fd, 0, path);
			server._pipeName = path;
			server._listen2(null, -1, -1, BACKLOG, fd);
			this.hostname = undefined;
			this.port = undefined;
			this.url = new URL(`unix://${path}`);
			return;
		}
		const port = Number(options.port ?? defaultPort());
		const hostname = options.hostname ?? options.host;
		const { fd, shown } = bind(hostname == null ? undefined : String(hostname), port);
		if (fd < 0) throw listenError(-fd, port, shown);
		server._listen2(null, -1, -1, BACKLOG, fd);
		this.hostname = shown;
		this.port = server.address().port;
		this.url = new URL(`http://${shown.includes(":") ? `[${shown}]` : shown}:${this.port}/`);
	}

	#setHandlers(options: Dynamic): void {
		if (typeof options.fetch !== "function") throw invalidArgType("options.fetch", "function", options.fetch);
		if (options.error !== undefined && typeof options.error !== "function") throw invalidArgType("options.error", "function", options.error);
		this.#fetch = options.fetch;
		this.#error = options.error;
	}

	/** The bound address: `{ address, family, port }`, or the Unix socket path. */
	get address(): Dynamic {
		return this.#http.address();
	}

	/** Requests whose response has not finished. */
	get pendingRequests(): number {
		return this.#pending;
	}

	/** Always 0: x2's server has no WebSockets. */
	get pendingWebSockets(): number {
		return 0;
	}

	/** Runs the `fetch` handler on `request` as if it had arrived, resolving to its `Response`. */
	fetch(request: Request): Promise<Response> {
		return this.#handle(request);
	}

	/** Never upgrades: x2's server has no WebSockets. */
	upgrade(): boolean {
		return false;
	}

	/** Always 0: x2's server has no WebSocket topics. */
	publish(): number {
		return 0;
	}

	/** Always 0: x2's server has no WebSocket topics. */
	subscriberCount(): number {
		return 0;
	}

	/** The client's `{ address, family, port }` for a request this server received, else `null`. */
	requestIP(request: Request): Dynamic {
		const socket = (request as Dynamic)[kSocket];
		if (socket === undefined || socket.remoteAddress === undefined) return null;
		return { address: socket.remoteAddress, family: socket.remoteFamily, port: socket.remotePort };
	}

	/** Closes `request`'s connection after `seconds` without traffic (0: never). */
	timeout(request: Request, seconds: number): void {
		(request as Dynamic)[kSocket]?.setTimeout(seconds * 1000);
	}

	/** Replaces the `fetch` and `error` handlers. */
	reload(options: Dynamic): this {
		this.#setHandlers(options);
		return this;
	}

	/**
	 * Stops listening; with `closeActiveConnections` every open connection is closed now,
	 * else idle ones are and the rest finish their requests. Resolves once the server closed.
	 */
	stop(closeActiveConnections = false): Promise<void> {
		const { promise, resolve } = Promise.withResolvers<void>();
		const server = this.#http;
		if (server._handle === null) {
			resolve();
			return promise;
		}
		server.close(() => resolve());
		if (closeActiveConnections) server.closeAllConnections();
		return promise;
	}

	/** Keeps the process alive while listening (the default). */
	ref(): this {
		this.#http.ref();
		return this;
	}

	/** Lets the process exit while the server still listens. */
	unref(): this {
		this.#http.unref();
		return this;
	}

	/** The handler's `Response` for `request`, or the error handler's, or Bun's fallbacks. */
	async #handle(request: Request): Promise<Response> {
		let result: unknown;
		try {
			result = await this.#fetch.call(this, request, this);
		} catch (error) {
			return this.#failed(error);
		}
		if (result instanceof Response) return result;
		console.error(new TypeError(`Expected a Response object, but received '${result === null ? "null" : typeof result}'`));
		return new Response(null, { status: 204 });
	}

	async #failed(error: unknown): Promise<Response> {
		if (this.#error !== undefined) {
			try {
				const result = await this.#error.call(this, error);
				if (result instanceof Response) return result;
			} catch (thrown) {
				error = thrown;
			}
		}
		console.error(error);
		return new Response("Something went wrong!", { status: 500, headers: { "content-type": "text/plain" } });
	}

	/** Turns a node:http exchange into a `Request`, runs the handlers and writes the `Response`. */
	async #respond(req: Dynamic, res: Dynamic): Promise<void> {
		this.#pending++;
		const abort = new AbortController();
		res.once("close", () => {
			this.#pending--;
			if (!res.writableFinished) abort.abort();
		});
		const host = req.headers.host ?? (this.port === undefined ? "localhost" : `${this.hostname}:${this.port}`);
		const method = req.method;
		const hasBody = method !== "GET" && method !== "HEAD";
		const headers = new Headers();
		const raw = req.rawHeaders;
		for (let index = 0; index < raw.length; index += 2) headers.append(raw[index], raw[index + 1]);
		const request = new Request(`http://${host}${req.url}`, {
			method,
			headers,
			body: hasBody ? (streamModule ??= natives.builtin("node:stream")).Readable.toWeb(req) : null,
			duplex: "half",
			signal: abort.signal,
		} as RequestInit);
		(request as Dynamic)[kSocket] = req.socket;
		const response = await this.#handle(request);
		if (res.destroyed) {
			await response.body?.cancel().catch(() => {});
			return;
		}
		res.statusCode = response.status;
		if (response.statusText) res.statusMessage = response.statusText;
		for (const [name, value] of response.headers) {
			if (name !== "set-cookie") res.setHeader(name, value);
		}
		const cookies = response.headers.getSetCookie();
		if (cookies.length > 0) res.setHeader("set-cookie", cookies);
		// Read through the internals: the `body` getter would turn a body in memory into a stream.
		const body = (responseModule ??= natives.builtin("internal:fetch/response")).responseInternal(response)?.body ?? null;
		// A body in memory without a Content-Type header is sent with its own type (`text/plain;charset=utf-8` for text).
		if (body?.type && !res.hasHeader("content-type")) res.setHeader("content-type", body.type);
		if (body === null) {
			res.end();
			return;
		}
		const bytes = (bodyModule ??= natives.builtin("internal:fetch/body")).syncBytesOf(response);
		if (bytes !== undefined) {
			// Also for HEAD, whose response carries no body.
			if (!res.hasHeader("content-length")) res.setHeader("content-length", bytes.byteLength);
			res.end(Buffer.from(bytes.buffer, bytes.byteOffset, bytes.byteLength));
			return;
		}
		const reader = (response.body as ReadableStream<Uint8Array>).getReader();
		try {
			for (;;) {
				const { done, value } = await reader.read();
				if (done) break;
				if (res.destroyed) {
					await reader.cancel();
					return;
				}
				if (!res.write(value)) {
					const { promise, resolve } = Promise.withResolvers<void>();
					const go = (): void => {
						res.off("drain", go);
						res.off("close", go);
						resolve();
					};
					res.on("drain", go);
					res.on("close", go);
					await promise;
				}
			}
			res.end();
		} catch (error) {
			console.error(error);
			res.destroy();
		}
	}
}

/** `Bun.serve(options)`: starts an HTTP server on `hostname`:`port` (or `unix`) answering with `fetch`. */
export function serve(options: unknown): Server {
	return new Server(options);
}
