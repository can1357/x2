// internal:websocket — the `WebSocket` client global as Bun provides it (RFC 6455 over node:net
// and node:tls): the WHATWG API (`readyState`, `send`, `close`, `binaryType`, `bufferedAmount`,
// the open/message/error/close events and their `on…` handlers) and Bun's additions: an options
// object (`protocols`, `headers`, `proxy`, `tls`) in place of the protocol list, `"nodebuffer"`
// as the default `binaryType`, `ping`/`pong`/`terminate`, and `ping`/`pong` events.
//
// `http:`/`https:` URLs connect as `ws:`/`wss:`. A proxy is reached with HTTP `CONNECT`.
// Incoming pings are answered at once. A connection that fails (no 101 response, a bad
// accept key, a protocol error) fires an `ErrorEvent` and then `close` with code 1006, as in
// Bun. No extension is offered, so frames are never compressed.

import { Buffer } from "node:buffer";
import * as net from "node:net";
import * as tls from "node:tls";
import { newPythonHash } from "internal:crypto/hash";
import { randomBytes } from "internal:crypto/random";
import { CloseEvent, ErrorEvent, Event, EventTarget, MessageEvent, defineEventHandlers } from "internal:event-target";
import { Blob, Headers } from "internal:web";
import { ObjectDefineProperty, SafeSetOf } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const CONNECTING = 0;
const OPEN = 1;
const CLOSING = 2;
const CLOSED = 3;

/** Frame opcodes. */
const CONTINUATION = 0x0;
const TEXT = 0x1;
const BINARY = 0x2;
const CLOSE = 0x8;
const PING = 0x9;
const PONG = 0xa;

/** Close codes. */
const NO_STATUS = 1005;
const ABNORMAL = 1006;
const PROTOCOL_ERROR = 1002;
const INVALID_DATA = 1007;

/** How long a closing handshake may take before the socket is dropped. */
const CLOSE_TIMEOUT_MS = 30_000;

const ACCEPT_GUID = "258EAFA5-E914-47DA-95CA-C5AB0DC85B11";
const TOKEN = /^[!#$%&'*+\-.^_`|~0-9A-Za-z]+$/;
const BINARY_TYPES = SafeSetOf(["nodebuffer", "arraybuffer", "blob"]);

const textDecoder = new TextDecoder("utf-8", { fatal: true });

/** Bun's `WebSocket` options. */
type WebSocketOptions = {
	protocols?: string | string[];
	protocol?: string;
	headers?: Dynamic;
	proxy?: string | { url: string; headers?: Dynamic };
	tls?: Dynamic;
};

/** The base64 SHA-1 the server must answer the handshake key with. */
function acceptKey(key: string): string {
	const sha1 = newPythonHash("sha1");
	sha1.update(Buffer.from(key + ACCEPT_GUID, "latin1"));
	return Buffer.from(sha1.digest()).toString("base64");
}

/** `data`'s bytes as a Buffer sharing its memory. */
function bytesOf(data: ArrayBuffer | ArrayBufferView): Buffer {
	return ArrayBuffer.isView(data) ? Buffer.from(data.buffer, data.byteOffset, data.byteLength) : Buffer.from(data);
}

/** A client frame: FIN set, `payload` masked with a fresh key. */
function frame(opcode: number, payload: Uint8Array): Buffer[] {
	const length = payload.length;
	const extra = length < 126 ? 0 : length < 0x10000 ? 2 : 8;
	const head = Buffer.alloc(2 + extra + 4);
	head[0] = 0x80 | opcode;
	if (extra === 0) head[1] = 0x80 | length;
	else if (extra === 2) {
		head[1] = 0x80 | 126;
		head.writeUInt16BE(length, 2);
	} else {
		head[1] = 0x80 | 127;
		head.writeUInt32BE(Math.floor(length / 2 ** 32), 2);
		head.writeUInt32BE(length >>> 0, 6);
	}
	const mask = randomBytes(4) as Buffer;
	mask.copy(head, 2 + extra);
	// A fresh, aligned copy lets whole words take the mask.
	const masked = Buffer.alloc(length);
	masked.set(payload);
	const words = length >>> 2;
	if (words > 0) {
		const view = new Uint32Array(masked.buffer, masked.byteOffset, words);
		const key = new Uint32Array(new Uint8Array(mask).buffer)[0];
		for (let i = 0; i < words; i++) view[i] ^= key;
	}
	for (let i = words << 2; i < length; i++) masked[i] ^= mask[i & 3];
	return [head, masked];
}

/** A connection failure: the text of the `ErrorEvent`, the close frame code to send (once
 * open), and the error behind it. */
class Failure {
	constructor(readonly reason: string, readonly code?: number, readonly cause?: unknown) {}
}

/** A WebSocket client connection (see the module notes). */
export class WebSocket extends EventTarget {
	static readonly CONNECTING = CONNECTING;
	static readonly OPEN = OPEN;
	static readonly CLOSING = CLOSING;
	static readonly CLOSED = CLOSED;
	declare readonly CONNECTING: number;
	declare readonly OPEN: number;
	declare readonly CLOSING: number;
	declare readonly CLOSED: number;
	declare onopen: ((event: Event) => void) | null;
	declare onmessage: ((event: MessageEvent) => void) | null;
	declare onerror: ((event: Event) => void) | null;
	declare onclose: ((event: CloseEvent) => void) | null;

	#url: string;
	#state = CONNECTING;
	#protocol = "";
	#binaryType = "nodebuffer";
	#socket: net.Socket | null = null;
	/** Bytes received and not parsed yet, in arrival order. */
	#chunks: Buffer[] = [];
	#buffered = 0;
	#handshaken = false;
	/** The opcode and parts of a fragmented message being received. */
	#message: { opcode: number; parts: Buffer[] } | null = null;
	#closeSent = false;
	#closeCode = NO_STATUS;
	#closeReason = "";
	#closeReceived = false;
	#closeTimer: NodeJS.Timeout | undefined = undefined;
	#finished = false;
	/** Sends waiting for a Blob's bytes, so frames leave in call order. */
	#sends: Promise<void> | null = null;

	constructor(url: string | URL, protocolsOrOptions?: string | string[] | WebSocketOptions) {
		super();
		let target: URL;
		try {
			target = new URL(String(url));
		} catch {
			throw new SyntaxError(`Invalid url for WebSocket ${url}`);
		}
		if (target.protocol === "http:") target.protocol = "ws:";
		else if (target.protocol === "https:") target.protocol = "wss:";
		if (target.protocol !== "ws:" && target.protocol !== "wss:") throw new SyntaxError(`Wrong url scheme for WebSocket ${target.href}`);
		if (target.hash !== "" || target.href.endsWith("#")) throw new SyntaxError(`URL has fragment component ${target.href}`);
		const options: WebSocketOptions = typeof protocolsOrOptions === "object" && protocolsOrOptions !== null && !Array.isArray(protocolsOrOptions)
			? protocolsOrOptions
			: { protocols: protocolsOrOptions };
		const listed = options.protocols ?? options.protocol;
		const protocols = listed === undefined ? [] : typeof listed === "string" ? [listed] : [...listed].map(String);
		const seen = new Set<string>();
		for (const protocol of protocols) {
			if (!TOKEN.test(protocol)) throw new SyntaxError(`Wrong protocol for WebSocket '${protocol}'`);
			if (seen.has(protocol)) throw new SyntaxError(`WebSocket protocols contain duplicates: '${protocol}'`);
			seen.add(protocol);
		}
		this.#url = target.href;
		this.#open(target, protocols, options);
	}

	get url(): string { return this.#url; }
	get readyState(): number { return this.#state; }
	get protocol(): string { return this.#protocol; }
	get extensions(): string { return ""; }
	get bufferedAmount(): number { return this.#socket?.writableLength ?? 0; }

	get binaryType(): string { return this.#binaryType; }
	set binaryType(type: string) {
		if (BINARY_TYPES.has(type)) this.#binaryType = type;
	}

	/** Sends a text (string) or binary (bytes, Blob) message.
	 * @throws {DOMException} `InvalidStateError` before the connection opens. */
	send(data: string | ArrayBuffer | ArrayBufferView | Blob): void {
		if (this.#state === CONNECTING) throw new DOMException("The object is in an invalid state.", "InvalidStateError");
		if (data instanceof Blob || this.#sends !== null) {
			const bytes = data instanceof Blob ? data.arrayBuffer() : Promise.resolve(data);
			const sends: Promise<void> = (this.#sends ?? Promise.resolve()).then(async () => {
				this.#sendNow(await bytes);
				if (this.#sends === sends) this.#sends = null;
			});
			this.#sends = sends;
			return;
		}
		this.#sendNow(data);
	}

	#sendNow(data: string | ArrayBuffer | ArrayBufferView): void {
		if (this.#state !== OPEN) return;
		if (typeof data === "string") this.#write(TEXT, Buffer.from(data, "utf8"));
		else if (data instanceof ArrayBuffer || ArrayBuffer.isView(data)) this.#write(BINARY, bytesOf(data));
		else this.#write(TEXT, Buffer.from(String(data), "utf8"));
	}

	/** Starts the closing handshake (or abandons a connection still opening).
	 * @throws {DOMException} `InvalidAccessError` for a code other than 1000 or 3000-4999,
	 * `SyntaxError` for a reason over 123 UTF-8 bytes. */
	close(code?: number, reason?: string): void {
		if (code !== undefined) {
			code = Math.trunc(Number(code));
			if (code !== 1000 && (code < 1000 || code > 1014 || (code >= 1004 && code <= 1006)) && (code < 3000 || code > 4999)) {
				throw new DOMException(
					`The close code must be a valid WebSocket close code (1000-1014, excluding the reserved codes 1004-1006, or in the range of 3000 to 4999). Received ${code}.`,
					"InvalidAccessError",
				);
			}
		}
		const text = reason === undefined ? Buffer.alloc(0) : Buffer.from(String(reason), "utf8");
		if (text.length > 123) {
			throw new DOMException(`The close reason must not be greater than 123 UTF-8 bytes. Received ${text.length} bytes.`, "SyntaxError");
		}
		if (this.#state === CLOSING || this.#state === CLOSED) return;
		if (this.#state === CONNECTING) {
			this.#fail(new Failure("WebSocket was closed before the connection was established"));
			return;
		}
		this.#state = CLOSING;
		this.#sendClose(code, text);
	}

	/** Bun's `ping(data?)`: a ping frame carrying up to 125 bytes. */
	ping(data?: string | ArrayBuffer | ArrayBufferView): void {
		this.#control(PING, data);
	}

	/** Bun's `pong(data?)`: an unsolicited pong frame. */
	pong(data?: string | ArrayBuffer | ArrayBufferView): void {
		this.#control(PONG, data);
	}

	/** Bun's `terminate()`: drops the connection without a closing handshake (close code 1006). */
	terminate(): void {
		if (this.#state === CLOSED) return;
		this.#socket?.destroy();
		this.#finish(ABNORMAL, "", false);
	}

	#control(opcode: number, data?: string | ArrayBuffer | ArrayBufferView): void {
		if (this.#state !== OPEN) return;
		const payload = data === undefined ? Buffer.alloc(0) : typeof data === "string" ? Buffer.from(data, "utf8") : bytesOf(data);
		this.#write(opcode, payload.subarray(0, 125));
	}

	#write(opcode: number, payload: Uint8Array): void {
		const socket = this.#socket;
		if (socket === null || socket.destroyed) return;
		const [head, body] = frame(opcode, payload);
		socket.cork();
		socket.write(head);
		if (body.length > 0) socket.write(body);
		socket.uncork();
	}

	#sendClose(code: number | undefined, reason: Uint8Array): void {
		if (this.#closeSent) return;
		this.#closeSent = true;
		let payload: Uint8Array = Buffer.alloc(0);
		if (code !== undefined) {
			const body = Buffer.alloc(2 + reason.length);
			body.writeUInt16BE(code, 0);
			body.set(reason, 2);
			payload = body;
		}
		this.#write(CLOSE, payload);
		this.#closeTimer = setTimeout(() => this.#socket?.destroy(), CLOSE_TIMEOUT_MS);
		this.#closeTimer.unref();
	}

	// -- Connection -------------------------------------------------------------------------

	#open(target: URL, protocols: string[], options: WebSocketOptions): void {
		const secure = target.protocol === "wss:";
		const host = target.hostname.startsWith("[") ? target.hostname.slice(1, -1) : target.hostname;
		const port = Number(target.port) || (secure ? 443 : 80);
		const handshake = (socket: net.Socket) => this.#handshake(socket, target, protocols, options.headers);
		const secured = (socket?: net.Socket) => {
			const servername = net.isIP(host) === 0 ? host : undefined;
			return tls.connect({ ...options.tls, host, port, servername, socket, ALPNProtocols: ["http/1.1"] });
		};
		const start = (socket: net.Socket) => {
			if (!secure) return handshake(socket);
			const wrapped = this.#watch(secured(socket));
			wrapped.once("secureConnect", () => handshake(wrapped));
		};
		if (options.proxy !== undefined) {
			this.#tunnel(options.proxy, host, port, start);
			return;
		}
		const socket = this.#watch(secure ? secured() : net.connect({ host, port }));
		socket.once(secure ? "secureConnect" : "connect", () => handshake(socket));
	}

	/** Makes `socket` the connection: an error fails it while it opens, its end closes it. */
	#watch(socket: net.Socket): net.Socket {
		this.#socket = socket;
		socket.on("error", (error: Error) => {
			if (this.#state === CONNECTING) this.#fail(new Failure("Failed to connect", undefined, error));
			else this.#finish(ABNORMAL, "", false);
		});
		socket.on("close", () => this.#closed());
		return socket;
	}

	/** Opens a `CONNECT` tunnel through `proxy` to `host:port`, then calls `next` with it. */
	#tunnel(proxy: WebSocketOptions["proxy"], host: string, port: number, next: (socket: net.Socket) => void): void {
		const config = typeof proxy === "string" ? { url: proxy } : proxy ?? { url: "" };
		const target = new URL(config.url);
		const secure = target.protocol === "https:";
		const proxyPort = Number(target.port) || (secure ? 443 : 80);
		const proxyHost = target.hostname.startsWith("[") ? target.hostname.slice(1, -1) : target.hostname;
		const socket = this.#watch(
			secure
				? tls.connect({ host: proxyHost, port: proxyPort, servername: net.isIP(proxyHost) === 0 ? proxyHost : undefined })
				: net.connect({ host: proxyHost, port: proxyPort }),
		);
		const authority = `${host.includes(":") ? `[${host}]` : host}:${port}`;
		const lines = [`CONNECT ${authority} HTTP/1.1`, `Host: ${authority}`];
		if (target.username !== "") {
			const credentials = `${decodeURIComponent(target.username)}:${decodeURIComponent(target.password)}`;
			lines.push(`Proxy-Authorization: Basic ${Buffer.from(credentials).toString("base64")}`);
		}
		if (config.headers !== undefined) for (const [name, value] of new Headers(config.headers)) lines.push(`${name}: ${value}`);
		socket.once(secure ? "secureConnect" : "connect", () => socket.write(`${lines.join("\r\n")}\r\n\r\n`));
		let received = Buffer.alloc(0);
		const onData = (chunk: Buffer) => {
			received = Buffer.concat([received, chunk]);
			const end = received.indexOf("\r\n\r\n");
			if (end === -1) return;
			socket.off("data", onData);
			const status = /^HTTP\/1\.[01] (\d{3})/.exec(received.subarray(0, end).toString("latin1"));
			if (status === null || status[1] !== "200") {
				socket.destroy();
				this.#fail(new Failure(`Proxy responded with status ${status?.[1] ?? "?"}`));
				return;
			}
			const rest = received.subarray(end + 4);
			if (rest.length > 0) socket.unshift(rest);
			next(socket);
		};
		socket.on("data", onData);
	}

	/** Sends the opening handshake on `socket` and reads frames once the server accepts it. */
	#handshake(socket: net.Socket, target: URL, protocols: string[], headers: Dynamic): void {
		if (this.#state !== CONNECTING) {
			socket.destroy();
			return;
		}
		socket.setNoDelay(true);
		const key = (randomBytes(16) as Buffer).toString("base64");
		const defaultPort = target.protocol === "wss:" ? "443" : "80";
		const lines = [
			`GET ${target.pathname}${target.search} HTTP/1.1`,
			`Host: ${target.hostname}${target.port !== "" && target.port !== defaultPort ? `:${target.port}` : ""}`,
			"Connection: Upgrade",
			"Upgrade: websocket",
			"Sec-WebSocket-Version: 13",
			`Sec-WebSocket-Key: ${key}`,
		];
		if (protocols.length > 0) lines.push(`Sec-WebSocket-Protocol: ${protocols.join(", ")}`);
		if (headers !== undefined && headers !== null) {
			for (const [name, value] of new Headers(headers)) {
				if (/^(host|connection|upgrade|sec-websocket-(version|key|protocol|extensions))$/i.test(name)) continue;
				lines.push(`${name}: ${value}`);
			}
		}
		socket.write(`${lines.join("\r\n")}\r\n\r\n`);
		socket.on("data", (chunk: Buffer) => this.#receive(chunk, key, protocols));
	}

	#receive(chunk: Buffer, key: string, protocols: string[]): void {
		this.#chunks.push(chunk);
		this.#buffered += chunk.length;
		if (!this.#handshaken) {
			const received = this.#chunks.length === 1 ? chunk : Buffer.concat(this.#chunks);
			const end = received.indexOf("\r\n\r\n");
			if (end === -1) {
				this.#chunks = [received];
				return;
			}
			const failure = this.#accept(received.subarray(0, end).toString("latin1"), key, protocols);
			if (failure !== null) {
				this.#fail(failure);
				return;
			}
			const rest = received.subarray(end + 4);
			this.#chunks = rest.length > 0 ? [rest] : [];
			this.#buffered = rest.length;
			this.#handshaken = true;
			this.#state = OPEN;
			this.dispatchEvent(new Event("open"));
		}
		this.#frames();
	}

	/** Checks the server's handshake response; the failure, or `null` when it accepted. */
	#accept(head: string, key: string, protocols: string[]): Failure | null {
		const [statusLine, ...lines] = head.split("\r\n");
		const status = /^HTTP\/1\.1 (\d{3})/.exec(statusLine);
		if (status === null) return new Failure("Invalid HTTP response");
		if (status[1] !== "101") return new Failure(`Expected 101 status code: ${status[1]}`);
		const fields = new Map<string, string>();
		for (const line of lines) {
			const colon = line.indexOf(":");
			if (colon > 0) fields.set(line.slice(0, colon).trim().toLowerCase(), line.slice(colon + 1).trim());
		}
		if (fields.get("upgrade")?.toLowerCase() !== "websocket") return new Failure("Invalid upgrade header");
		if (!(fields.get("connection") ?? "").toLowerCase().split(",").some((token) => token.trim() === "upgrade")) {
			return new Failure("Invalid connection header");
		}
		if (fields.get("sec-websocket-accept") !== acceptKey(key)) return new Failure("Mismatch websocket accept header");
		if (fields.has("sec-websocket-extensions")) return new Failure("Server sent an extension that was not requested");
		const protocol = fields.get("sec-websocket-protocol");
		if (protocol !== undefined) {
			if (!protocols.includes(protocol)) return new Failure("Server sent a subprotocol that was not requested");
			this.#protocol = protocol;
		}
		return null;
	}

	// -- Frames ------------------------------------------------------------------------------

	/** The next `count` received bytes, consumed. */
	#take(count: number): Buffer {
		if (count === 0) return Buffer.alloc(0);
		this.#buffered -= count;
		const first = this.#chunks[0];
		if (first.length > count) {
			this.#chunks[0] = first.subarray(count);
			return first.subarray(0, count);
		}
		if (first.length === count) {
			this.#chunks.shift();
			return first;
		}
		const out = Buffer.alloc(count);
		let filled = 0;
		while (filled < count) {
			const chunk = this.#chunks[0];
			const used = Math.min(chunk.length, count - filled);
			out.set(chunk.subarray(0, used), filled);
			filled += used;
			if (used === chunk.length) this.#chunks.shift();
			else this.#chunks[0] = chunk.subarray(used);
		}
		return out;
	}

	/** The byte `at` positions into the unparsed input (which holds more than `at`). */
	#peek(at: number): number {
		for (const chunk of this.#chunks) {
			if (at < chunk.length) return chunk[at];
			at -= chunk.length;
		}
		return 0;
	}

	/** Parses and handles every complete frame received. */
	#frames(): void {
		while (this.#state !== CLOSED && this.#buffered >= 2) {
			const first = this.#peek(0);
			const second = this.#peek(1);
			const opcode = first & 0x0f;
			const fin = (first & 0x80) !== 0;
			let length = second & 0x7f;
			let headSize = 2;
			if (length === 126) headSize = 4;
			else if (length === 127) headSize = 10;
			if (this.#buffered < headSize) return;
			if (length === 126) length = this.#peek(2) * 0x100 + this.#peek(3);
			else if (length === 127) {
				let high = 0;
				for (let i = 2; i < 6; i++) high = high * 0x100 + this.#peek(i);
				let low = 0;
				for (let i = 6; i < 10; i++) low = low * 0x100 + this.#peek(i);
				if (high >= 0x200000) return this.#fail(new Failure("Frame too large", 1009));
				length = high * 2 ** 32 + low;
			}
			if ((second & 0x80) !== 0) return this.#fail(new Failure("Received a masked frame from the server", PROTOCOL_ERROR));
			if ((first & 0x70) !== 0) return this.#fail(new Failure("Received a frame with reserved bits set", PROTOCOL_ERROR));
			const control = (opcode & 0x8) !== 0;
			if (control && (!fin || length > 125)) return this.#fail(new Failure("Received an invalid control frame", PROTOCOL_ERROR));
			if (this.#buffered < headSize + length) return;
			this.#take(headSize);
			const payload = this.#take(length);
			if (control) this.#onControl(opcode, payload);
			else this.#onData(opcode, fin, payload);
		}
	}

	#onData(opcode: number, fin: boolean, payload: Buffer): void {
		if (opcode === CONTINUATION) {
			if (this.#message === null) return this.#fail(new Failure("Received a continuation without a message", PROTOCOL_ERROR));
			this.#message.parts.push(payload);
		} else if (opcode === TEXT || opcode === BINARY) {
			if (this.#message !== null) return this.#fail(new Failure("Received a new message inside a fragmented one", PROTOCOL_ERROR));
			this.#message = { opcode, parts: [payload] };
		} else {
			return this.#fail(new Failure(`Received an unknown opcode ${opcode}`, PROTOCOL_ERROR));
		}
		if (!fin) return;
		const { opcode: kind, parts } = this.#message;
		this.#message = null;
		const bytes = parts.length === 1 ? parts[0] : Buffer.concat(parts);
		if (this.#state !== OPEN) return;
		let data: unknown;
		if (kind === TEXT) {
			try {
				data = textDecoder.decode(bytes);
			} catch {
				return this.#fail(new Failure("Received invalid UTF-8 text", INVALID_DATA));
			}
		} else if (this.#binaryType === "arraybuffer") {
			data = bytes.buffer.slice(bytes.byteOffset, bytes.byteOffset + bytes.byteLength);
		} else if (this.#binaryType === "blob") {
			data = new Blob([bytes]);
		} else {
			data = bytes;
		}
		this.dispatchEvent(new MessageEvent("message", { data }));
	}

	#onControl(opcode: number, payload: Buffer): void {
		if (opcode === PING) {
			this.#write(PONG, payload);
			this.dispatchEvent(new MessageEvent("ping", { data: payload }));
		} else if (opcode === PONG) {
			this.dispatchEvent(new MessageEvent("pong", { data: payload }));
		} else if (opcode === CLOSE) {
			if (payload.length === 1) return this.#fail(new Failure("Received an invalid close frame", PROTOCOL_ERROR));
			let reason = "";
			if (payload.length >= 2) {
				try {
					reason = textDecoder.decode(payload.subarray(2));
				} catch {
					return this.#fail(new Failure("Received an invalid close reason", INVALID_DATA));
				}
			}
			this.#closeReceived = true;
			this.#closeCode = payload.length >= 2 ? payload.readUInt16BE(0) : NO_STATUS;
			this.#closeReason = reason;
			if (this.#state === OPEN) this.#state = CLOSING;
			this.#sendClose(payload.length >= 2 ? this.#closeCode : undefined, Buffer.alloc(0));
			this.#socket?.end();
		} else {
			this.#fail(new Failure(`Received an unknown opcode ${opcode}`, PROTOCOL_ERROR));
		}
	}

	// -- Closing -----------------------------------------------------------------------------

	/** Fails the connection: an `ErrorEvent`, then `close` with code 1006. */
	#fail(failure: Failure): void {
		if (this.#state === CLOSED) return;
		const socket = this.#socket;
		if (failure.code !== undefined && this.#handshaken && !this.#closeSent) {
			this.#closeSent = true;
			const body = Buffer.alloc(2);
			body.writeUInt16BE(failure.code, 0);
			this.#write(CLOSE, body);
			socket?.end();
		} else {
			socket?.destroy();
		}
		this.#state = CLOSED;
		const message = `WebSocket connection to '${this.#url}' failed: ${failure.reason}`;
		const error = failure.cause === undefined ? new Error(message) : new Error(message, { cause: failure.cause });
		this.dispatchEvent(new ErrorEvent("error", { message, error }));
		this.#finish(ABNORMAL, "", false);
	}

	/** The socket closed: the end of the closing handshake, or of an abandoned connection. */
	#closed(): void {
		if (this.#closeReceived && this.#closeSent) this.#finish(this.#closeCode, this.#closeReason, true);
		else if (this.#state === CONNECTING) this.#fail(new Failure("Connection closed before the handshake completed"));
		else this.#finish(ABNORMAL, "", false);
	}

	/** Dispatches `close` once. */
	#finish(code: number, reason: string, wasClean: boolean): void {
		clearTimeout(this.#closeTimer);
		if (this.#finished) return;
		this.#finished = true;
		this.#state = CLOSED;
		this.#chunks = [];
		this.#buffered = 0;
		this.dispatchEvent(new CloseEvent("close", { code, reason, wasClean }));
	}
}

for (let index = 0, items = [["CONNECTING", CONNECTING], ["OPEN", OPEN], ["CLOSING", CLOSING], ["CLOSED", CLOSED]] as const; index < items.length; index++) {
	const name = items[index][0], value = items[index][1];
	ObjectDefineProperty(WebSocket.prototype, name, { value, enumerable: true });
}
defineEventHandlers(WebSocket.prototype, ["open", "message", "error", "close"]);
