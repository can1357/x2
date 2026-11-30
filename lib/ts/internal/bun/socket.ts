// Bun stream sockets share node:net's handles and event loop, but, unlike Node's
// Writable, write() reports the bytes accepted and leaves the suffix to the caller.
import * as net from "internal:net";
import { Server as NetServer, Socket as NetSocket, isIP } from "node:net";
import { Buffer } from "node:buffer";
import { readFileSync } from "node:fs";
import { blobBytesSync, blobInternal } from "internal:blob";
import { codedError, lookupErrorCode } from "internal:errors";
import { exactBuffer, isAnyArrayBuffer, markHandled, viewBytes } from "internal:webstreams/util";
import type * as TLS from "node:tls";
import * as natives from "internal:modules";
import { ObjectDefineProperties, ObjectDefineProperty, ObjectGetOwnPropertyDescriptor, ObjectGetOwnPropertyNames, ReflectDeleteProperty } from "internal:primordials";

// Loading node:tls opens the system CA store; plain sockets need neither it nor OpenSSL.
let tlsModule: typeof TLS | undefined;
function tls(): typeof TLS {
	return tlsModule ??= natives.builtin("node:tls");
}

type Transport = NetSocket | TLS.TLSSocket;
type BinaryType = "buffer" | "arraybuffer" | "uint8array";
type Handler = (this: BunSocket, socket: BunSocket, ...args: unknown[]) => unknown;
const callbackNames = ["open", "close", "error", "data", "drain", "handshake", "end", "connectError", "timeout", "session", "keylog", "serverName", "alpnCallback"] as const;
type CallbackName = typeof callbackNames[number];
type Callbacks = Partial<Record<CallbackName, Handler>> & { binaryType: BinaryType };
type HandlerCell = { callbacks: Callbacks };
type Endpoint = { hostname: string; port: number } | { unix: string } | { fd: number };
type Options = {
	endpoint: Endpoint;
	callbacks: Callbacks;
	data: unknown;
	allowHalfOpen: boolean;
	pauseOnConnect: boolean;
	ipv6Only: boolean;
	reusePort: boolean;
	tls: Record<string, unknown> | undefined;
	localAddress: string | undefined;
	localPort: number | undefined;
};

function optionsError(message: string): Error {
	return codedError("ERR_INVALID_ARG_TYPE", message, TypeError);
}
function rangeError(message: string): Error {
	return codedError("ERR_OUT_OF_RANGE", message, RangeError);
}
function record(value: unknown): value is Record<string, unknown> {
	return typeof value === "object" && value !== null || typeof value === "function";
}
function callback(value: unknown): value is Handler {
	return typeof value === "function";
}
function own(value: Record<string, unknown>, name: string): unknown {
	return Object.hasOwn(value, name) ? value[name] : undefined;
}
function capitalized(name: string): string {
	return name.charAt(0).toUpperCase() + name.slice(1);
}
function handlers(value: unknown, server: boolean): Callbacks {
	if (!record(value)) throw optionsError("SocketOptions.socket is required");
	const binary = own(value, "binaryType");
	if (binary != null && binary !== "buffer" && binary !== "uint8array" && binary !== "arraybuffer") {
		throw optionsError('SocketHandler.binaryType must be "arraybuffer", "buffer", or "uint8array"');
	}
	const result: Callbacks = { binaryType: binary ?? "buffer" };
	for (const name of callbackNames) {
		const fn = own(value, name);
		if (fn == null) continue;
		if (!callback(fn)) throw optionsError(`Expected "on${capitalized(name)}" callback to be a function`);
		if (name !== "connectError" || !server) result[name] = fn;
	}
	if (!result.data && !result.drain) throw optionsError('Expected at least "data" or "drain" callback');
	return result;
}
function reloadHandlers(value: unknown, server: boolean, label: string): Callbacks {
	if (!record(value)) throw optionsError("Expected options object");
	if (!("socket" in value)) throw new Error(label);
	return handlers(value.socket, server);
}
function flag(value: Record<string, unknown>, name: string): boolean {
	const setting = own(value, name);
	if (setting === undefined) return false;
	if (typeof setting !== "boolean") throw optionsError(`SocketOptions.${name} must be a boolean`);
	return setting;
}
function portNumber(value: unknown): number {
	const num = Number(value);
	if (!Number.isInteger(num)) throw rangeError(`SocketOptions.port must be an integer (received ${String(value)})`);
	if (num < 0 || num > 65535) throw rangeError(`SocketOptions.port must be in the range [0, 65535] (received ${String(value)})`);
	return num;
}
function descriptorNumber(value: unknown): number {
	if (typeof value !== "number" && typeof value !== "bigint") throw optionsError("SocketOptions.fd must be a number");
	const num = Number(value);
	if (!Number.isInteger(num) || num < -2147483648 || num > 2147483647) throw rangeError("SocketOptions.fd must be a 32-bit integer");
	return num;
}
function endpoint(opts: Record<string, unknown>): Endpoint {
	const fd = own(opts, "fd");
	if (fd !== undefined) return { fd: descriptorNumber(fd) };
	const unix = own(opts, "unix");
	if (unix) {
		if (typeof unix !== "string") throw optionsError('SocketOptions.unix must be a string');
		const path = /^(file|unix|sock):\/\//.test(unix) ? unix.slice(7) : unix;
		if (!path) throw optionsError('Expected a non-empty "unix" path');
		return { unix: path };
	}
	const host = own(opts, "hostname") ?? own(opts, "host");
	if (!host) throw optionsError('Expected either "hostname" or "unix"');
	let hostname = String(host);
	if (!hostname) throw optionsError('Expected a non-empty "hostname"');
	if (hostname.includes("\0")) throw optionsError('"hostname" must not contain null bytes');
	let port = own(opts, "port");
	if (port == null) {
		const url = URL.parse(hostname);
		if (!url?.port) throw optionsError('Missing "port"');
		port = url.port;
		hostname = url.hostname;
	}
	if (hostname.startsWith("[") && hostname.endsWith("]")) hostname = hostname.slice(1, -1);
	return { hostname, port: portNumber(port) };
}
function bytes(value: unknown, label: string): Uint8Array {
	if (typeof value === "string") return Buffer.from(value);
	if (ArrayBuffer.isView(value) || isAnyArrayBuffer(value)) return viewBytes(value);
	const blob = blobInternal(value);
	if (blob !== undefined) {
		const memory = blobBytesSync(blob);
		if (memory !== null) return memory;
		const part = blob.parts[0];
		const source = part?.store.reference;
		if (blob.parts.length === 1 && source !== undefined) {
			const data: Uint8Array = readFileSync("path" in source ? source.path : source.fd);
			return data.subarray(part.offset, part.offset + part.length);
		}
	}
	throw optionsError(label);
}
function tlsOptions(value: unknown, isServer: boolean, host?: string): Record<string, unknown> | undefined {
	if (value == null || value === false) return undefined;
	if (value !== true && (!record(value) || Array.isArray(value) || typeof value === "function")) throw optionsError("TLSOptions must be an object");
	const options = value === true ? {} : { ...value };
	options.host = host;
	options.servername = options.serverName ?? options.servername ?? (!isServer && host && !isIP(host) ? host : undefined);
	options.isServer = isServer;
	options.allowHalfOpen = true;
	if (options.rejectUnauthorized === undefined && !isServer && process.env.NODE_TLS_REJECT_UNAUTHORIZED === "0") {
		options.rejectUnauthorized = false;
	}
	return options;
}
function parse(value: unknown, server: boolean): Options {
	if (!record(value)) throw optionsError(server ? "Expected object" : "Expected options object");
	const callbacks = handlers(own(value, "socket"), server);
	const target = endpoint(value);
	const exclusive = flag(value, "exclusive");
	const reusePort = flag(value, "reusePort");
	const localAddress = !server && own(value, "localAddress");
	const localPort = !server && own(value, "localPort");
	return {
		endpoint: target,
		callbacks,
		data: own(value, "data"),
		allowHalfOpen: flag(value, "allowHalfOpen"),
		pauseOnConnect: Boolean(own(value, "pauseOnConnect")),
		ipv6Only: flag(value, "ipv6Only"),
		reusePort: reusePort && !exclusive,
		tls: tlsOptions(own(value, "tls"), server, "hostname" in target ? target.hostname : undefined),
		localAddress: typeof localAddress === "string" && isIP(localAddress) ? localAddress : undefined,
		localPort: typeof localPort === "number" && localPort > 0 && localPort <= 65535 ? Math.trunc(localPort) : undefined,
	};
}

function listenError(status: number, address: string, port?: number, dns = false): Error {
	const code = lookupErrorCode(status);
	const syscall = dns ? "getaddrinfo" : "listen";
	const error = codedError(code, dns ? `getaddrinfo ${code} ${address}` : `Failed to listen at ${address}`);
	return Object.assign(error, { syscall, errno: -status, address }, port === undefined ? undefined : { port });
}
function connectError(error: unknown): Error {
	if (!record(error)) return new Error("Failed to connect");
	const code = typeof error.code === "string" ? error.code : "ECONNREFUSED";
	const dns = error.syscall === "getaddrinfo";
	const result = codedError(code, dns && typeof error.message === "string" ? error.message : "Failed to connect");
	return Object.assign(result, { syscall: dns ? "getaddrinfo" : "connect", errno: error.errno });
}
function invalidFdError(): Error {
	return Object.assign(codedError("EINVAL", "Failed to connect"), { syscall: "connect", errno: -22 });
}
const BACKLOG = 512;

class Listener {
	readonly #server: NetServer;
	readonly #endpoint: Endpoint;
	readonly #handlers: HandlerCell;
	readonly #active = new Set<BunSocket>();
	#data: unknown;
	#stopped = false;
	#port: number | undefined;

	constructor(options: Options) {
		const target = options.endpoint;
		const tlsConfig = options.tls;
		const context = tlsConfig === undefined ? undefined : tlsConfig.secureContext ?? tls().createSecureContext(tlsConfig, true);
		this.#endpoint = target;
		this.#handlers = { callbacks: options.callbacks };
		this.#data = options.data;
		const server = this.#server = new NetServer({ allowHalfOpen: true, noDelay: true, pauseOnConnect: true });
		server.on("connection", (raw: NetSocket) => {
			const transport = tlsConfig === undefined ? raw : new (tls().TLSSocket)(raw, { ...tlsConfig, pauseOnConnect: options.pauseOnConnect }, context);
			const Connection = tlsConfig === undefined ? BunSocket : BunTLSSocket;
			const conn = new Connection(raw, transport, options, this.#handlers, this, this.#data, false,
				(socket) => this.#active.delete(socket));
			this.#active.add(conn);
			BunSocket.open(conn);
		});
		let fd: number;
		if ("unix" in target) {
			fd = net.listenUnix(target.unix, BACKLOG);
			if (fd < 0) throw listenError(fd, target.unix);
		} else if ("fd" in target) {
			if (target.fd < 0) throw listenError(-22, "");
			fd = target.fd;
		} else {
			let address = target.hostname;
			if (!isIP(address)) {
				const endpoints = net.lookupSync(address, 0, 0);
				if (typeof endpoints === "number") throw listenError(endpoints, address, undefined, true);
				if (!endpoints.length) throw codedError("ENOTFOUND", `getaddrinfo ENOTFOUND ${address}`);
				address = endpoints[0][0];
			}
			const flags = Number(options.ipv6Only && isIP(address) === 6) | (options.reusePort ? 2 : 0);
			fd = net.listen(address, target.port, BACKLOG, flags);
			if (fd < 0) throw listenError(fd, target.hostname, target.port);
		}
		server.listen({ fd });
		if (!server.listening) {
			// Binding above succeeds synchronously; an explicitly supplied bad fd can
			// still be refused by Node's adoption path, which also queues 'error'.
			server.once("error", () => undefined);
			throw listenError(-22, "");
		}
		if ("hostname" in target) this.#port = server.address().port;
	}
	get data(): unknown { return this.#data; }
	set data(data: unknown) { this.#data = data; }
	get fd(): number { return this.#server._handle?.fd ?? -1; }
	get hostname(): string | undefined { return "hostname" in this.#endpoint ? this.#endpoint.hostname : undefined; }
	get port(): number | undefined { return this.#port; }
	get unix(): string | undefined { return "unix" in this.#endpoint ? this.#endpoint.unix : undefined; }
	getsockname(out: unknown): void {
		if (this.#stopped) return;
		if (!record(out)) throw optionsError("Expected object");
		const address = this.#server.address();
		if (typeof address === "object" && address !== null) {
			out.family = address.family;
			out.address = address.address;
			out.port = address.port;
		}
	}
	ref(): void { this.#server.ref(); }
	unref(): void { this.#server.unref(); }
	reload(options: unknown): void {
		if (arguments.length === 0 || this.#stopped && !this.#active.size) throw new Error("Expected 1 argument");
		this.#handlers.callbacks = reloadHandlers(options, true, 'Expected "socket" object');
	}
	stop(closeActive: boolean | undefined): void {
		if (!this.#stopped) {
			this.#stopped = true;
			this.#server.close();
		}
		if (closeActive === true) for (const socket of this.#active) BunSocket.stop(socket);
	}
	[Symbol.dispose](): void { this.stop(undefined); }
}

function report(error: unknown): void {
	queueMicrotask(() => { throw error; });
}
function amount(value: unknown, field: string): number {
	if (typeof value !== "number" || !Number.isInteger(value)) throw optionsError(`Expected ${field} to be an integer`);
	if (value < 0 || value > Number.MAX_SAFE_INTEGER) throw rangeError(`${field} must be in the range [0, ${Number.MAX_SAFE_INTEGER}] (received ${value})`);
	return value;
}
function writeBytes(value: unknown, start: unknown, size: unknown): Uint8Array {
	if (typeof start === "string") {
		if (typeof value === "string") return Buffer.from(value, start);
		start = undefined;
	}
	const input = bytes(value, 'Expected a string, TypedArray, ArrayBuffer or Blob');
	if (start === undefined && size === undefined) return input;
	const offset = start === undefined ? 0 : amount(start, "byteOffset");
	const length = size === undefined ? input.byteLength : amount(size, "byteLength");
	if (offset > input.byteLength) throw rangeError(`byteOffset must be in the range [0, ${input.byteLength}] (received ${offset})`);
	if (length > input.byteLength - offset) throw rangeError(`byteLength must be in the range [0, ${input.byteLength - offset}] (received ${length})`);
	return input.subarray(offset, offset + length);
}

class BunSocket {
	readonly #raw: NetSocket;
	readonly #stream: Transport;
	readonly #secure: TLS.TLSSocket | undefined;
	readonly #options: Options;
	readonly #handlers: HandlerCell;
	readonly #listener: Listener | undefined;
	readonly #onClosed: ((socket: BunSocket) => void) | undefined;
	readonly #pipeWrite: boolean;
	#data: unknown;
	#connecting: boolean;
	#opened = false;
	#detached = false;
	#closed = false;
	#writeShutdown = false;
	#readShutdown = false;
	#peerEnded = false;
	#endPending = false;
	#paused = false;
	#waitingDrain = false;
	#tlsReady = false;
	#tlsRejected = false;
	#authorizationError: Error | null = null;
	#networkError: unknown;
	#written = 0;
	#resolve: ((socket: BunSocket) => void) | undefined;
	#reject: ((error: unknown) => void) | undefined;
	#address: string | undefined;
	#family: string | undefined;
	#port: number | undefined;
	#peerAddress: string | undefined;
	#peerFamily: string | undefined;
	#peerPort: number | undefined;
	#upgrade: BunSocket | undefined;
	#rawTwin = false;

	constructor(raw: NetSocket, stream: Transport, options: Options, handlers: HandlerCell,
		listener: Listener | undefined, data: unknown, connecting: boolean, onClosed?: (socket: BunSocket) => void) {
		this.#raw = raw;
		this.#stream = stream;
		if (stream !== raw) this.#secure = stream;
		this.#options = options;
		this.#handlers = handlers;
		this.#listener = listener;
		this.#onClosed = onClosed;
		this.#pipeWrite = process.platform === "win32" && "unix" in options.endpoint;
		this.#data = data;
		this.#connecting = connecting;
		stream.on("data", this.#receive);
		stream.on("end", this.#end);
		stream.on("error", this.#error);
		stream.once("close", this.#close);
		stream.on("timeout", this.#timeout);
		if (this.#secure) {
			stream.once("secure", this.#handshake);
			stream.on("session", this.#session);
			stream.on("keylog", this.#keylog);
			stream.on("serverName", this.#serverName);
		} else {
			raw.on("bunDrain", this.#drain);
		}
		if (options.pauseOnConnect) this.pause();
		if (connecting) raw.prependOnceListener("connect", this.#connect);
	}

	static open(socket: BunSocket): void { socket.#connect(); }
	static stop(socket: BunSocket): void {
		if (socket.#upgrade) { BunSocket.stop(socket.#upgrade); return; }
		socket.#detached = true;
		socket.#stream.destroy();
		if (!socket.#secure) socket.#close();
	}
	static dial(options: Options): Promise<BunSocket> {
		const target = options.endpoint;
		const config = options.tls;
		const context = config === undefined ? undefined : config.secureContext ?? tls().createSecureContext(config);
		const { promise, resolve, reject } = Promise.withResolvers<BunSocket>();
		if (options.callbacks.connectError) markHandled(promise);
		const fromFd = "fd" in target;
		let raw: NetSocket;
		let openError: unknown;
		try {
			if (fromFd && target.fd < 0) throw invalidFdError();
			raw = new NetSocket({ fd: fromFd ? target.fd : undefined, allowHalfOpen: true });
		} catch (error) {
			if (!fromFd) throw error;
			openError = error;
			raw = new NetSocket({ allowHalfOpen: true });
		}
		if (!fromFd) {
			try {
				if ("unix" in target) {
					// Node disambiguates numeric path names from ports, even in options.
					const path = /^\d+$/.test(target.unix) ? `./${target.unix}` : target.unix;
					raw.connect({ path });
				} else {
					raw.connect({ port: target.port, host: target.hostname, localAddress: options.localAddress, localPort: options.localPort });
				}
			} catch (error) {
				openError = error;
			}
		}
		const stream = config === undefined || openError !== undefined ? raw : new (tls().TLSSocket)(raw, config, context);
		const Connection = stream === raw ? BunSocket : BunTLSSocket;
		const socket = new Connection(raw, stream, options, { callbacks: options.callbacks }, undefined, options.data, !fromFd && openError === undefined);
		socket.#resolve = resolve;
		socket.#reject = reject;
		if (fromFd || openError !== undefined) {
			queueMicrotask(() => {
				if (openError !== undefined) socket.#failConnect(openError);
				else socket.#connect();
			});
		}
		return promise;
	}

	#connect = (): void => {
		this.#connecting = false;
		if (this.#detached) return;
		this.#raw.setNoDelay(true);
		this.#resolve?.(this);
		this.#resolve = undefined;
		this.#reject = undefined;
		if (!this.#secure || this.#handlers.callbacks.handshake) this.#open();
		if (!this.#detached) {
			// Pausing the application stream cannot prevent TLS handshake records.
			if (this.#secure) this.#raw.resume();
			if (!this.#paused) this.#stream.resume();
		}
	};
	#open(): void {
		if (this.#opened || this.#detached) return;
		this.#opened = true;
		this.#invoke("open");
	}
	#invoke(name: CallbackName, ...args: unknown[]): void {
		const handler = this.#handlers.callbacks[name];
		if (handler === undefined) return;
		try {
			const result = handler.call(this, this, ...args);
			if ((name === "open" || name === "handshake") && result instanceof Error) throw result;
		} catch (error) {
			if (name === "error") report(error);
			else this.#report(error);
			if (name === "open") this.close();
		}
	}
	#report(error: unknown): void {
		if (this.#handlers.callbacks.error) this.#invoke("error", error);
		else report(error);
	}
	#failConnect(error: unknown): void {
		const reject = this.#reject;
		this.#reject = undefined;
		this.#resolve = undefined;
		this.#connecting = false;
		this.#detached = true;
		this.#closed = true;
		this.#stream.destroy();
		const failure = connectError(error);
		try {
			if (this.#handlers.callbacks.connectError) this.#invoke("connectError", connectError(error));
		} finally { reject?.(failure); }
	}
	#receive = (data: Uint8Array): void => {
		if (this.#detached || this.#readShutdown || !this.#handlers.callbacks.data) return;
		const binaryType = this.#handlers.callbacks.binaryType;
		this.#invoke("data", binaryType === "buffer" ? data
			: binaryType === "uint8array" ? new Uint8Array(data.buffer, data.byteOffset, data.byteLength)
			: exactBuffer(data));
	};
	#end = (): void => {
		if (this.#detached || this.#readShutdown) return;
		this.#peerEnded = true;
		const hasEnd = this.#handlers.callbacks.end !== undefined;
		this.#invoke("end");
		if (!this.#detached && (this.#writeShutdown || !this.#options.allowHalfOpen || !hasEnd)) this.close();
	};
	#drain = (): void => {
		if (this.#detached || this.#writeShutdown) return;
		if (this.#endPending) { this.#finish(); return; }
		this.#invoke("drain");
	};
	#timeout = (): void => {
		if (this.#detached) return;
		this.#invoke("timeout");
		this.close();
	};
	#error = (error: Error): void => {
		if (this.#connecting) { this.#failConnect(error); return; }
		if (this.#detached) return;
		if (this.#secure && !this.#tlsReady) {
			this.#tlsRejected = true;
			this.#authorizationError = error;
			if (this.#handlers.callbacks.handshake) this.#invoke("handshake", false, error);
			else this.#open();
			return;
		}
		if (this.#secure || (record(error) && error.syscall === "write")) this.#invoke("error", error);
		else this.#networkError = error;
	};
	#close = (): void => {
		if (this.#closed) return;
		this.#closed = true;
		this.#detached = true;
		this.#onClosed?.(this);
		this.#invoke("close", this.#networkError);
	};
	#handshake = (): void => {
		if (this.#detached || !this.#secure) return;
		this.#tlsReady = true;
		this.#authorizationError = this.#secure.getAuthorizationError();
		const authorization = this.#authorizationError;
		const matchesName = !record(authorization) || authorization.code !== "ERR_TLS_CERT_ALTNAME_INVALID";
		if (this.#handlers.callbacks.handshake) this.#invoke("handshake", matchesName, authorization);
		else this.#open();
	};
	#session = (session: Uint8Array): void => { if (!this.#detached) this.#invoke("session", session); };
	#keylog = (line: Uint8Array): void => { if (!this.#detached) this.#invoke("keylog", line); };
	#serverName = (name: string): void => { if (!this.#detached) this.#invoke("serverName", name); };

	get data(): unknown { return this.#data; }
	set data(value: unknown) { this.#data = value; }
	get fd(): number { return this.#detached ? -1 : this.#raw._handle?.fd ?? -1; }
	get listener(): Listener | undefined { return this.#detached ? undefined : this.#listener; }
	get localAddress(): string | undefined { return this.#address ??= this.#detached ? undefined : this.#raw.localAddress; }
	get localFamily(): string | undefined { return this.#family ??= this.#detached ? undefined : this.#raw.localFamily; }
	get localPort(): number | undefined { return this.#port ??= this.#detached ? undefined : this.#raw.localPort; }
	get remoteAddress(): string | undefined { return this.#peerAddress ??= this.#detached ? undefined : this.#raw.remoteAddress; }
	get remoteFamily(): string | undefined { return this.#peerFamily ??= this.#detached ? undefined : this.#raw.remoteFamily; }
	get remotePort(): number | undefined { return this.#peerPort ??= this.#detached ? undefined : this.#raw.remotePort; }
	get readyState(): -1 | 1 | 2 { return this.#detached ? -1 : this.#connecting ? 2 : 1; }
	get bytesWritten(): number { return this.#written; }
	get authorized(): boolean { return this.#secure?.authorized ?? false; }
	get alpnProtocol(): string | false { return this.#secure?.alpnProtocol ?? false; }

	write(data: unknown, byteOffset?: number, byteLength?: number): number {
		if (this.#detached || this.#writeShutdown || this.#tlsRejected) return -1;
		if (arguments.length === 0) throw new Error("Expected at least 1 argument");
		return this.#write(writeBytes(data, byteOffset, byteLength));
	}
	#write(bytes: Uint8Array): number {
		let count: number;
		if (this.#secure || this.#pipeWrite) {
			// A memory BIO can have a bounded record in flight when its ciphertext
			// cannot reach the OS yet. Windows named pipes similarly need libuv's
			// overlapped write instead of uv_try_write().
			const queued = this.#stream.writableLength;
			count = Math.min(bytes.length, Math.max(0, 16384 - queued));
			if (count < bytes.length) this.#waitingDrain = true;
			if (count !== 0) {
				const chunk = count === bytes.length ? bytes : bytes.subarray(0, count);
				const retained = queued !== 0 || this.#secure?.secureConnecting ? Buffer.from(chunk) : chunk;
				this.#stream.write(retained, (error?: Error) => {
					if (!error && this.#waitingDrain && this.#stream.writableLength === 0) {
						this.#waitingDrain = false;
						this.#drain();
					}
				});
			}
		} else {
			count = this.#raw._handle?._writeDirect(bytes) ?? -1;
		}
		if (count > 0) this.#written += count;
		return count;
	}
	#finish(): void {
		this.#endPending = false;
		this.#writeShutdown = true;
		this.#detached = true;
		if (this.#secure || this.#pipeWrite) {
			this.#stream.resume();
			this.#stream.end(() => {
				if (!this.#secure || this.#peerEnded || this.#readShutdown || this.#tlsRejected) this.#stream.destroy();
			});
		} else {
			// There is no JS-side write queue; the kernel sends the bytes previously
			// accepted by write() followed by FIN when libuv closes the handle.
			this.#stream.destroy();
			this.#close();
		}
	}
	end(data?: unknown, byteOffset?: number, byteLength?: number): number {
		if (this.#detached || this.#writeShutdown || this.#tlsRejected) return -1;
		const bytes = data === undefined ? undefined : writeBytes(data, byteOffset, byteLength);
		const written = bytes === undefined ? 0 : this.#write(bytes);
		if (written >= 0) {
			if (bytes === undefined || written === bytes.length) this.#finish();
			else this.#endPending = true;
		}
		return written;
	}
	close(): void {
		if (this.#upgrade !== undefined) { this.#upgrade.close(); return; }
		if (this.#detached) return;
		if (this.#tlsRejected || this.#writeShutdown) {
			this.#detached = true;
			this.#stream.destroy();
			if (!this.#secure) this.#close();
		} else this.#finish();
	}
	terminate(): void {
		if (this.#detached) return;
		this.#detached = true;
		if (this.#raw.remoteFamily !== undefined) this.#raw.resetAndDestroy();
		else this.#raw.destroy();
		if (this.#secure) this.#stream.destroy();
		this.#close();
	}
	shutdown(read?: boolean): void {
		if (this.#detached) return;
		if (read) {
			if (this.#readShutdown) return;
			this.#readShutdown = true;
			this.#stream.pause();
			this.#raw._handle?._shutdownRead();
			if (this.#writeShutdown) this.close();
		} else if (!this.#writeShutdown) {
			this.#writeShutdown = true;
			this.#stream.end(() => { if (this.#peerEnded || this.#readShutdown) this.close(); });
		}
	}
	pause(): void {
		if (this.#detached) return;
		this.#paused = true;
		this.#stream.pause();
	}
	resume(): void {
		if (this.#detached || this.#readShutdown) return;
		this.#paused = false;
		this.#stream.resume();
	}
	ref(): void { if (!this.#detached) this.#raw.ref(); }
	unref(): void { if (!this.#detached) this.#raw.unref(); }
	timeout(seconds: unknown): void {
		if (this.#detached) return;
		if (arguments.length === 0) throw new Error("Expected 1 argument, got 0");
		const time = Number(seconds) | 0;
		if (time < 0) throw new Error("Timeout must be a positive integer");
		this.#stream.setTimeout(time * 1000);
	}
	reload(options: unknown): void {
		if (arguments.length === 0) throw new Error("Expected 1 argument");
		if (this.#detached) return;
		const callbacks = reloadHandlers(options, this.#listener !== undefined, 'Expected "socket" option');
		if (!this.#detached) this.#handlers.callbacks = callbacks;
	}
	setNoDelay(on?: boolean): boolean {
		if (this.#detached || this.#connecting) return false;
		return this.localFamily === undefined || (this.#raw._handle?.setNoDelay(on === undefined || Boolean(on)) ?? -1) === 0;
	}
	setKeepAlive(on?: boolean, initialDelay?: number): boolean {
		if (this.#detached || this.#connecting) return false;
		if (this.localFamily === undefined) return true;
		const delay = Math.max(0, Math.floor(Number(initialDelay ?? 0) / 1000));
		return (this.#raw._handle?.setKeepAlive(Boolean(on), delay) ?? -1) === 0;
	}
	setTypeOfService(tos: number): number {
		const value = arguments.length === 0 ? 0 : amount(tos, "tos");
		if (value > 255) throw rangeError(`tos must be in the range [0, 255] (received ${value})`);
		return this.#detached ? -1 : this.#raw._handle?._setTypeOfService(value) ?? -1;
	}
	getTypeOfService(): number { return this.#detached ? -1 : this.#raw._handle?._getTypeOfService() ?? -1; }
	flush(): void {
		// The unbuffered TCP send is already flushed; TLS hands every complete record
		// to its underlying writable before returning from the TLS write.
		if (!this.#detached && this.#endPending) this.#finish();
	}
	[Symbol.dispose](): void { this.end(); }

	getAuthorizationError(): Error | null { return this.#authorizationError; }
	getCertificate(): unknown { return this.#detached && this.#secure ? null : this.#secure?.getCertificate(); }
	getCipher(): unknown { return this.#secure?.getCipher(); }
	getEphemeralKeyInfo(): unknown { return this.#secure?.getEphemeralKeyInfo(); }
	getPeerCertificate(detailed?: boolean): unknown { return this.#detached || !this.#secure ? null : this.#secure.getPeerCertificate(detailed); }
	getPeerX509Certificate(): unknown { return this.#secure?.getPeerX509Certificate(); }
	getX509Certificate(): unknown { return this.#secure?.getX509Certificate(); }
	getServername(): unknown { return this.#detached ? undefined : this.#secure?.getServername(); }
	setServername(name: string): void { if (!this.#detached) this.#secure?.setServername(name); }
	getSession(): unknown { return this.#secure?.getSession(); }
	setSession(session: unknown): void {
		if (!this.#detached && this.#secure) this.#secure.setSession(session);
	}
	getSharedSigalgs(): unknown { return this.#secure?.getSharedSigalgs(); }
	getTLSFinishedMessage(): unknown { return this.#secure?.getFinished(); }
	getTLSPeerFinishedMessage(): unknown { return this.#secure?.getPeerFinished(); }
	getTLSTicket(): unknown { return this.#secure?.getTLSTicket(); }
	getTLSVersion(): string | null {
		return this.#detached || !this.#secure ? null : this.#secure.getProtocol() ?? "unknown";
	}
	isSessionReused(): boolean { return this.#secure?.isSessionReused() ?? false; }
	setMaxSendFragment(size?: number): boolean { return size !== undefined && (this.#secure?.setMaxSendFragment(size) ?? false); }
	setVerifyMode(requestCert: boolean, rejectUnauthorized: boolean): void {
		if (!this.#detached) this.#secure?.setVerifyMode(requestCert, rejectUnauthorized);
	}
	disableRenegotiation(): void { this.#secure?.disableRenegotiation(); }
	renegotiate(): void { this.#secure?.renegotiate(); }
	exportKeyingMaterial(length: number, label: string, context?: unknown): unknown {
		return this.#secure?.exportKeyingMaterial(length, label, context === undefined ? undefined : bytes(context, "Expected TLS exporter context bytes"));
	}
	setKeyCert(options: unknown): void {
		if (!this.#detached) this.#secure?.setKeyCert(options);
	}

	upgradeTLS(value: unknown): [BunSocket, BunSocket] {
		if (arguments.length === 0) throw new Error("Expected 1 arguments");
		if (this.#secure || this.#rawTwin || this.#detached || this.#connecting) throw optionsError("Expected a connected TCP socket");
		if (!record(value)) throw new Error("Expected options object");
		if (!("socket" in value)) throw new Error('Expected "socket" option');
		const callbacks = handlers(value.socket, false);
		const server = value.isServer === undefined ? this.#listener !== undefined : Boolean(value.isServer);
		const endpoint = this.#options.endpoint;
		const host = server ? undefined : "hostname" in endpoint ? endpoint.hostname : this.remoteAddress;
		const config = tlsOptions(value.tls ?? true, server, host);
		if (config === undefined) throw optionsError("Expected TLS options");
		const initial = value.initialData == null ? undefined : Buffer.from(bytes(value.initialData, "Expected initialData bytes"));
		if (this.#detached) throw optionsError("Expected a connected TCP socket");
		const stream = new (tls().TLSSocket)(this.#raw, config);
		const raw = new BunTLSSocket(this.#raw, this.#raw, this.#options, this.#handlers, this.#listener, this.#data, false,
			() => this.#onClosed?.(this));
		raw.#rawTwin = true;
		raw.#opened = true;
		raw.#written = this.#written;
		raw.#removeReadHandlers();
		raw.#connect();
		const secure = new BunTLSSocket(this.#raw, stream, this.#options, { callbacks }, undefined, own(value, "data"), false);
		this.#removeReadHandlers();
		this.#raw.off("close", this.#close);
		this.#raw.off("error", this.#error);
		this.#raw.off("bunDrain", this.#drain);
		this.#upgrade = secure;
		this.#detached = true;
		queueMicrotask(() => {
			secure.#connect();
			if (initial !== undefined && !secure.#detached) stream._feedInitialData(initial);
		});
		return [raw, secure];
	}
	#removeReadHandlers(): void {
		this.#raw.off("data", this.#receive);
		this.#raw.off("end", this.#end);
		this.#raw.off("timeout", this.#timeout);
	}
}

function publicPrototype(proto: object, tag: string, source = proto): void {
	ReflectDeleteProperty(proto, "constructor");
	const keys = ObjectGetOwnPropertyNames(source);
	for (let i = 0; i < keys.length; i++) {
		const key = keys[i];
		if (key === "constructor") continue;
		const desc = ObjectGetOwnPropertyDescriptor(source, key);
		if (desc) ObjectDefineProperty(proto, key, { ...desc, enumerable: true, configurable: false });
	}
	const dispose = ObjectGetOwnPropertyDescriptor(source, Symbol.dispose)?.value;
	ObjectDefineProperties(proto, {
		[Symbol.dispose]: { value: dispose, configurable: true },
		[Symbol.toStringTag]: { value: tag, configurable: true },
	});
}
class BunTLSSocket extends BunSocket {}
publicPrototype(BunTLSSocket.prototype, "TLSSocket", BunSocket.prototype);
ReflectDeleteProperty(BunSocket.prototype, "getX509Certificate");
ReflectDeleteProperty(BunSocket.prototype, "getPeerX509Certificate");
publicPrototype(BunSocket.prototype, "TCPSocket");
publicPrototype(Listener.prototype, "Listener");

/** Create a TCP or Unix stream listener, binding before returning. */
export function listen(options: unknown): Listener {
	return new Listener(parse(options, true));
}

/** Connect to a TCP or Unix endpoint; invalid arguments throw before dialing. */
export function connect(options: unknown): Promise<BunSocket> {
	return BunSocket.dial(parse(options, false));
}
