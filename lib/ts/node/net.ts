// node:net — TCP and Unix-domain stream sockets and servers (lib/net.js) on the host reactor
// (ADR 0185, ADR 0190): sockets are non-blocking descriptors from `internal:net`, watched
// with `internal:spawn`'s `watch`, so a JS program waits on them in the event loop like
// libuv's poll phase.
//
// - `Socket` is a `Duplex`. Reading starts at once (or on `resume()` with
//   `pauseOnConnect`); each readiness report reads until the socket would block, the chunk
//   is short or `push()` reports backpressure, which stops the read interest until `_read`.
//   A write goes out at once when the kernel takes it; the rest waits for writability, and
//   the write callback (hence `'drain'`) follows the last byte. `end()` shuts the sending
//   side down after the queued writes. A watch keeps the loop alive only while it waits for
//   something (reading or writing) and is referenced, as an active libuv handle does.
// - `connect` resolves names with `node:dns` `lookup` and tries every address in order,
//   moving on after an error or `autoSelectFamilyAttemptTimeout` (Node's happy eyeballs);
//   errors are Node's (`connect ECONNREFUSED 127.0.0.1:80`, an `AggregateError` when
//   every address failed).
// - `Server` accepts until the listener would block, emits `'connection'`, counts its
//   connections and emits `'close'` once closed and drained.
// Not here: `BlockList`, `SocketAddress`, listening on or wrapping handles, IPC and
// cluster handle passing, `resetAndDestroy`, `reusePort`.

import * as io from "internal:spawn";
import * as native from "internal:net";
import * as errnoCodes from "py:errno";
import { callSoon, nextTick } from "internal:loop";
import { Buffer } from "node:buffer";
import { EventEmitter } from "node:events";
import { Duplex } from "node:stream";
import { lookup as dnsLookup } from "node:dns";
import { codedError, invalidArgType, invalidArgValue, uvErrmapGet } from "internal:errors";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;
type Callback = (err?: Dynamic) => void;

const READABLE = 1;
const WRITABLE = 2;
const HANGUP = 4;
const ERROR = 8;
const EAGAIN: number = errnoCodes.EAGAIN;
const EWOULDBLOCK: number = errnoCodes.EWOULDBLOCK;
const EINTR: number = errnoCodes.EINTR;
const ENOTCONN: number = errnoCodes.ENOTCONN;
const ECONNABORTED: number = errnoCodes.ECONNABORTED;
const EMFILE: number = errnoCodes.EMFILE;
const ENFILE: number = errnoCodes.ENFILE;

/** Read sizes: one 64 KiB slab is shared by successive reads until less than 16 KiB is left. */
const POOL_SIZE = 65536;
const MIN_READ = 16384;
let pool: Buffer | null = null;
let poolOffset = 0;

let autoSelectFamilyDefault = true;
let autoSelectFamilyAttemptTimeoutDefault = 250;

export function getDefaultAutoSelectFamily(): boolean {
	return autoSelectFamilyDefault;
}

export function setDefaultAutoSelectFamily(value: boolean): void {
	if (typeof value !== "boolean") throw invalidArgType("value", "boolean", value);
	autoSelectFamilyDefault = value;
}

export function getDefaultAutoSelectFamilyAttemptTimeout(): number {
	return autoSelectFamilyAttemptTimeoutDefault;
}

export function setDefaultAutoSelectFamilyAttemptTimeout(value: number): void {
	if (typeof value !== "number" || !Number.isInteger(value) || value < 1) throw invalidArgValue("value", value);
	autoSelectFamilyAttemptTimeoutDefault = value < 10 ? 10 : value;
}

// ---------------------------------------------------------------------------------------
// Addresses.
// ---------------------------------------------------------------------------------------

function isIPv4Text(input: string): boolean {
	const parts = input.split(".");
	if (parts.length !== 4) return false;
	for (const part of parts) {
		if (part.length === 0 || part.length > 3) return false;
		for (let i = 0; i < part.length; i++) {
			const c = part.charCodeAt(i);
			if (c < 48 || c > 57) return false;
		}
		if (part.length > 1 && part[0] === "0") return false;
		if (Number(part) > 255) return false;
	}
	return true;
}

function isIPv6Text(input: string): boolean {
	let text = input;
	const zone = text.indexOf("%");
	if (zone !== -1) {
		if (zone === text.length - 1) return false;
		text = text.slice(0, zone);
	}
	if (text.length < 2) return false;
	let groups = text.split(":");
	let words = 0;
	const last = groups[groups.length - 1];
	if (last.includes(".")) {
		if (!isIPv4Text(last)) return false;
		groups = groups.slice(0, -1);
		groups.push("0", "0");
	}
	const doubleColon = text.indexOf("::");
	if (doubleColon !== -1 && text.indexOf("::", doubleColon + 1) !== -1) return false;
	for (let i = 0; i < groups.length; i++) {
		const group = groups[i];
		if (group.length === 0) {
			if (doubleColon === -1) return false;
			continue;
		}
		if (group.length > 4) return false;
		for (let j = 0; j < group.length; j++) {
			const c = group.charCodeAt(j) | 0x20;
			if (!((c >= 48 && c <= 57) || (c >= 97 && c <= 102))) return false;
		}
		words++;
	}
	if (doubleColon === -1) return words === 8 && groups.length === 8;
	if (text.startsWith(":") && !text.startsWith("::")) return false;
	if (text.endsWith(":") && !text.endsWith("::")) return false;
	return words < 8;
}

export function isIPv4(input: unknown): boolean {
	return isIPv4Text(String(input));
}

export function isIPv6(input: unknown): boolean {
	return isIPv6Text(String(input));
}

/** 4, 6 or 0 (not an IP address). */
export function isIP(input: unknown): number {
	const text = String(input);
	if (isIPv4Text(text)) return 4;
	if (isIPv6Text(text)) return 6;
	return 0;
}

function isPipeName(s: unknown): boolean {
	return typeof s === "string" && toNumber(s) === false;
}

function toNumber(x: unknown): number | false {
	const n = Number(x);
	return n >= 0 ? n : false;
}

function validatePort(port: unknown, name = "Port", allowZero = true): number {
	if (
		(typeof port !== "number" && typeof port !== "string") ||
		(typeof port === "string" && port.trim().length === 0) ||
		+port !== +port >>> 0 ||
		+port > 0xffff ||
		(port === 0 && !allowZero)
	) {
		throw codedError("ERR_SOCKET_BAD_PORT", `${name} should be >= 0 and < 65536. Received ${typeof port === "string" ? `type string ('${port}')` : `type ${typeof port} (${String(port)})`}.`, RangeError);
	}
	return +port | 0;
}

// ---------------------------------------------------------------------------------------
// Errors.
// ---------------------------------------------------------------------------------------

/** `${syscall} ${code}` with Node's negative `errno` (`errnoException`). */
export function errnoException(errno: number, syscall: string, original?: string): Dynamic {
	const [code] = uvErrmapGet(errno);
	const message = original ? `${syscall} ${code} ${original}` : `${syscall} ${code}`;
	const err: Dynamic = new Error(message);
	err.errno = -errno;
	err.code = code;
	err.syscall = syscall;
	return err;
}

/** `${syscall} ${code} ${address}:${port}` (`exceptionWithHostPort`). */
export function exceptionWithHostPort(errno: number, syscall: string, address: string, port?: number): Dynamic {
	const [code] = uvErrmapGet(errno);
	let details = "";
	if (port && port > 0) details = ` ${address}:${port}`;
	else if (address) details = ` ${address}`;
	const err: Dynamic = new Error(`${syscall} ${code}${details}`);
	err.errno = -errno;
	err.code = code;
	err.syscall = syscall;
	err.address = address;
	if (port) err.port = port;
	return err;
}

/** `${syscall} ${code}: ${message} ${address}:${port}` (`uvExceptionWithHostPort`). */
function uvExceptionWithHostPort(errno: number, syscall: string, address: string | null, port: number): Dynamic {
	const [code, uvmsg] = uvErrmapGet(errno);
	let details = "";
	if (port && port > 0) details = ` ${address}:${port}`;
	else if (address) details = ` ${address}`;
	const err: Dynamic = new Error(`${syscall} ${code}: ${uvmsg}${details}`);
	err.code = code;
	err.errno = -errno;
	err.syscall = syscall;
	err.address = address;
	if (port) err.port = port;
	return err;
}

const errSocketClosed = () => codedError("ERR_SOCKET_CLOSED", "Socket is closed");
const errSocketClosedBeforeConnection = () => codedError("ERR_SOCKET_CLOSED_BEFORE_CONNECTION", "Socket closed before the connection was established");

function familyName(family: number): string {
	return family === 6 ? "IPv6" : family === 4 ? "IPv4" : "Unix";
}

// ---------------------------------------------------------------------------------------
// Socket.
// ---------------------------------------------------------------------------------------

const kBytesRead = Symbol("kBytesRead");
const kBytesWritten = Symbol("kBytesWritten");
const kSetNoDelay = Symbol("kSetNoDelay");
const kSetKeepAlive = Symbol("kSetKeepAlive");
const kSetKeepAliveInitialDelay = Symbol("kSetKeepAliveInitialDelay");
const kTimeout = Symbol("kTimeout");

interface PendingWrite {
	bytes: Uint8Array;
	offset: number;
	cb: Callback;
}

function onReadableStreamEnd(this: Socket): void {
	if (!this.allowHalfOpen) this.write = writeAfterFIN;
}

function writeAfterFIN(this: Socket, chunk: Dynamic, encoding?: Dynamic, cb?: Dynamic): boolean {
	if (!this.writableEnded) return Duplex.prototype.write.call(this, chunk, encoding, cb);
	if (typeof encoding === "function") cb = encoding;
	const er: Dynamic = new Error("This socket has been ended by the other party");
	er.code = "EPIPE";
	if (typeof cb === "function") nextTick(cb, er);
	this.destroy(er);
	return false;
}

/** Normalizes `connect`'s arguments: `[options, callback]`. */
export function _normalizeArgs(args: Dynamic[]): Dynamic[] {
	if (args.length === 0) return [{}, null];
	const arg0 = args[0];
	let options: Dynamic = {};
	if (typeof arg0 === "object" && arg0 !== null) {
		options = arg0;
	} else if (isPipeName(arg0)) {
		options.path = arg0;
	} else {
		options.port = arg0;
		if (args.length > 1 && typeof args[1] === "string") options.host = args[1];
	}
	const cb = args[args.length - 1];
	return [options, typeof cb === "function" ? cb : null];
}

export class Socket extends Duplex {
	connecting = false;
	_hadError = false;
	_host: string | null = null;
	_parent: Dynamic = null;
	_pendingData: Dynamic = null;
	_pendingEncoding = "";
	_peername: Dynamic = null;
	_sockname: Dynamic = null;
	server: Dynamic = null;
	_server: Dynamic = null;
	timeout = 0;
	autoSelectFamilyAttemptedAddresses?: string[];
	[kBytesRead] = 0;
	[kBytesWritten] = 0;
	[kSetNoDelay] = false;
	[kSetKeepAlive] = false;
	[kSetKeepAliveInitialDelay] = 0;
	[kTimeout]: Dynamic = null;
	/** The descriptor, or -1. */
	#fd = -1;
	#token = 0;
	/** The events the watch asks for. */
	#events = 0;
	/** Whether the program wants the socket referenced (`ref`/`unref`). */
	#refed = true;
	/** Whether the reactor counts the watch (referenced and waiting for something). */
	#active = true;
	#reading = false;
	#readEnded = false;
	#pending: PendingWrite | null = null;
	#connectTimer: Dynamic = null;
	/** `[address, port, errors, next]` of the connection under way. */
	#connectAddress: Dynamic = null;

	constructor(options?: Dynamic) {
		if (typeof options === "number") options = { fd: options };
		else options = { ...options };
		options.allowHalfOpen = !!options.allowHalfOpen;
		options.emitClose = false;
		options.autoDestroy = true;
		options.decodeStrings = false;
		super(options);
		if (options.noDelay) this[kSetNoDelay] = true;
		if (options.keepAlive) {
			this[kSetKeepAlive] = true;
			this[kSetKeepAliveInitialDelay] = ~~(options.keepAliveInitialDelay / 1000);
		}
		this.on("end", onReadableStreamEnd);
		if (typeof options.fd === "number" && options.fd >= 0) {
			this.#attach(options.fd);
			if (options.readable !== false) {
				if (options.pauseOnConnect) this.readableFlowing = false;
				else if (!options.manualStart) this.read(0);
			}
		}
		if (options.signal) {
			const signal = options.signal;
			const onAbort = () => this.destroy(Object.assign(new Error("The operation was aborted"), { name: "AbortError", code: "ABORT_ERR" }));
			if (signal.aborted) nextTick(onAbort);
			else signal.addEventListener("abort", onAbort, { once: true });
		}
	}

	// --- the descriptor and its watch ---------------------------------------------------

	#attach(fd: number): void {
		this.#fd = fd;
		this.#readEnded = false;
		if (this[kSetNoDelay]) native.setNoDelay(fd, true);
		if (this[kSetKeepAlive]) native.setKeepAlive(fd, true, this[kSetKeepAliveInitialDelay]);
	}

	#setEvents(events: number): void {
		if (this.#fd < 0) return;
		if (this.#token === 0) {
			if (events === 0) return;
			this.#events = events;
			this.#token = io.watch(this.#fd, events, (bits: number) => this.#onReady(bits));
			this.#active = true;
		} else if (events !== this.#events) {
			this.#events = events;
			io.setEvents(this.#token, events);
		}
		const active = this.#refed && events !== 0;
		if (active !== this.#active) {
			this.#active = active;
			io.setRef(this.#token, active);
		}
	}

	#interest(): number {
		let events = 0;
		if (this.connecting || this.#pending !== null) events |= WRITABLE;
		if (this.#reading && !this.connecting) events |= READABLE;
		return events;
	}

	#onReady(bits: number): void {
		if (this.#fd < 0) return;
		if (this.connecting) {
			if (bits & (WRITABLE | ERROR | HANGUP)) this.#connected();
			return;
		}
		if (this.#reading && bits & (READABLE | HANGUP | ERROR)) this.#readLoop();
		if (this.#fd >= 0 && this.#pending !== null && bits & (WRITABLE | ERROR | HANGUP)) this.#flush();
	}

	#closeHandle(): boolean {
		const fd = this.#fd;
		if (fd < 0) return false;
		this.#fd = -1;
		if (this.#token !== 0) {
			io.unwatch(this.#token);
			this.#token = 0;
		}
		this.#events = 0;
		this.#reading = false;
		io.close(fd);
		return true;
	}

	// --- reading ---------------------------------------------------------------------------

	#readLoop(): void {
		for (let round = 0; round < 64; round++) {
			if (pool === null || pool.length - poolOffset < MIN_READ) {
				pool = Buffer.allocUnsafe(POOL_SIZE);
				poolOffset = 0;
			}
			const slab = pool;
			const offset = poolOffset;
			const room = slab.length - offset;
			const got = native.readInto(this.#fd, slab, offset, room);
			if (got > 0) {
				poolOffset = (offset + got + 7) & ~7;
				this[kBytesRead] += got;
				if (this[kTimeout] !== null) this[kTimeout].refresh();
				const chunk = new Buffer(slab.buffer, slab.byteOffset + offset, got);
				if (!this.push(chunk)) {
					this.#reading = false;
					this.#setEvents(this.#interest());
					return;
				}
				if (this.#fd < 0 || !this.#reading) return;
				if (got < room) return;
			} else if (got === 0) {
				this.#reading = false;
				this.#readEnded = true;
				this.#setEvents(this.#interest());
				if (!this.readableEnded) this.push(null);
				this.read(0);
				return;
			} else {
				const errno = -got;
				if (errno === EAGAIN || errno === EWOULDBLOCK || errno === EINTR) return;
				this.destroy(errnoException(errno, "read"));
				return;
			}
		}
	}

	_read(_n: number): void {
		if (this.connecting || this.#fd < 0) {
			if (this.connecting) this.once("connect", () => this._read(_n));
			return;
		}
		if (this.#readEnded || this.#reading) return;
		this.#reading = true;
		this.#setEvents(this.#interest());
	}

	// --- writing ---------------------------------------------------------------------------

	_writeGeneric(writev: boolean, data: Dynamic, encoding: string, cb: Callback): void {
		if (this.connecting) {
			this._pendingData = data;
			this._pendingEncoding = encoding;
			const onClose = () => cb(errSocketClosedBeforeConnection());
			this.once("connect", () => {
				this.off("close", onClose);
				this._writeGeneric(writev, data, encoding, cb);
			});
			this.once("close", onClose);
			return;
		}
		this._pendingData = null;
		this._pendingEncoding = "";
		if (this.#fd < 0) {
			cb(errSocketClosed());
			return;
		}
		let bytes: Uint8Array;
		if (writev) {
			const parts: Uint8Array[] = [];
			let total = 0;
			for (let i = 0; i < data.length; i++) {
				const entry = data[i];
				const part = typeof entry.chunk === "string" ? Buffer.from(entry.chunk, entry.encoding) : entry.chunk;
				parts.push(part);
				total += part.length;
			}
			bytes = Buffer.concat(parts, total);
		} else {
			bytes = typeof data === "string" ? Buffer.from(data, encoding) : data;
		}
		if (this[kTimeout] !== null) this[kTimeout].refresh();
		const written = bytes.length === 0 ? 0 : native.send(this.#fd, bytes, 0);
		if (written === bytes.length) {
			this[kBytesWritten] += written;
			cb();
			return;
		}
		if (written < 0 && -written !== EAGAIN && -written !== EWOULDBLOCK) {
			cb(errnoException(-written, "write"));
			return;
		}
		const offset = written > 0 ? written : 0;
		this[kBytesWritten] += offset;
		this.#pending = { bytes, offset, cb };
		this.#setEvents(this.#interest());
	}

	#flush(): void {
		const pending = this.#pending as PendingWrite;
		while (pending.offset < pending.bytes.length) {
			const written = native.send(this.#fd, pending.bytes, pending.offset);
			if (written < 0) {
				const errno = -written;
				if (errno === EAGAIN || errno === EWOULDBLOCK) return;
				this.#pending = null;
				this.#setEvents(this.#interest());
				pending.cb(errnoException(errno, "write"));
				return;
			}
			pending.offset += written;
			this[kBytesWritten] += written;
		}
		this.#pending = null;
		this.#setEvents(this.#interest());
		pending.cb();
	}

	_write(data: Dynamic, encoding: string, cb: Callback): void {
		this._writeGeneric(false, data, encoding, cb);
	}

	_writev(chunks: Dynamic[], cb: Callback): void {
		this._writeGeneric(true, chunks, "", cb);
	}

	_final(cb: Callback): void {
		if (this.pending) {
			this.once("connect", () => this._final(cb));
			return;
		}
		if (this.#fd < 0) {
			cb();
			return;
		}
		const done = io.shutdownWrite(this.#fd);
		if (done < 0 && -done !== ENOTCONN) {
			cb(errnoException(-done, "shutdown"));
			return;
		}
		cb();
	}

	// --- destruction -----------------------------------------------------------------------

	_destroy(exception: Dynamic, cb: Callback): void {
		if (this[kTimeout] !== null) {
			clearTimeout(this[kTimeout]);
			this[kTimeout] = null;
		}
		this.#clearConnectTimer();
		this.connecting = false;
		this.#pending = null;
		if (this.#closeHandle()) {
			const isException = !!exception;
			cb(exception);
			callSoon(() => this.emit("close", isException));
		} else {
			const isException = !!exception;
			cb(exception);
			nextTick(() => this.emit("close", isException));
		}
		if (this._server) {
			this._server._connections--;
			if (this._server._emitCloseIfDrained) this._server._emitCloseIfDrained();
		}
	}

	destroySoon(): void {
		if (this.writable) this.end();
		if (this.writableFinished) this.destroy();
		else this.once("finish", this.destroy);
	}

	// --- connecting ------------------------------------------------------------------------

	connect(...args: Dynamic[]): this {
		let normalized: Dynamic[];
		if (Array.isArray(args[0]) && args[0].length === 2 && typeof args[0][0] === "object") normalized = args[0];
		else normalized = _normalizeArgs(args);
		const [options, cb] = normalized;
		if (this.write !== Socket.prototype.write) this.write = Socket.prototype.write;
		if (this.destroyed) {
			this._peername = null;
			this._sockname = null;
			this.#readEnded = false;
			this._undestroy();
		}
		if (cb !== null) this.once("connect", cb);
		if (this.#fd >= 0 || this.connecting) throw codedError("ERR_SOCKET_CONNECTION_IN_PROGRESS", "Socket connection already in progress");
		if (options.timeout) this.setTimeout(options.timeout);
		if (options.noDelay) this[kSetNoDelay] = true;
		if (options.keepAlive) {
			this[kSetKeepAlive] = true;
			this[kSetKeepAliveInitialDelay] = ~~((options.keepAliveInitialDelay ?? 0) / 1000);
		}
		const { path } = options;
		this.connecting = true;
		if (path) {
			if (typeof path !== "string") throw invalidArgType("options.path", "string", path);
			this.#connectTo(path, 0, true, []);
		} else {
			this.#lookupAndConnect(options);
		}
		return this;
	}

	#lookupAndConnect(options: Dynamic): void {
		const { localAddress, localPort } = options;
		if (localAddress || localPort) throw codedError("ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "Binding a client socket to a local address is not supported");
		const host = options.host || "localhost";
		let { port } = options;
		if (typeof host !== "string") throw invalidArgType("options.host", "string", host);
		if (port === undefined) throw codedError("ERR_MISSING_ARGS", 'The "options" or "port" or "path" argument must be specified', TypeError);
		if (typeof port !== "number" && typeof port !== "string") throw invalidArgType("options.port", ["number", "string"], port);
		port = validatePort(port);
		this._host = host;
		const addressType = isIP(host);
		if (addressType) {
			nextTick(() => {
				if (this.connecting) this.#connectTo(host, port, false, []);
			});
			return;
		}
		if (options.lookup != null && typeof options.lookup !== "function") throw invalidArgType("options.lookup", "Function", options.lookup);
		const lookup = options.lookup || dnsLookup;
		const autoSelectFamily = options.autoSelectFamily ?? autoSelectFamilyDefault;
		const dnsOpts: Dynamic = { family: options.family ? +options.family : 0, hints: options.hints || 0, all: autoSelectFamily };
		const attemptTimeout = options.autoSelectFamilyAttemptTimeout ?? autoSelectFamilyAttemptTimeoutDefault;
		lookup(host, dnsOpts, (err: Dynamic, ip: Dynamic, family: Dynamic) => {
			if (!this.connecting) return;
			if (err) {
				this.emit("lookup", err, ip, family, host);
				this.destroy(err);
				return;
			}
			let addresses: { address: string; family: number }[];
			if (Array.isArray(ip)) addresses = ip;
			else addresses = [{ address: ip, family }];
			if (addresses.length === 0) {
				const e: Dynamic = new Error(`getaddrinfo ENOTFOUND ${host}`);
				e.code = "ENOTFOUND";
				e.syscall = "getaddrinfo";
				e.hostname = host;
				this.destroy(e);
				return;
			}
			const first = addresses[0];
			this.emit("lookup", null, first.address, first.family, host);
			if (addresses.length > 1) {
				// Alternate families, starting with the first one returned.
				const ordered: { address: string; family: number }[] = [];
				const same = addresses.filter(a => a.family === first.family);
				const other = addresses.filter(a => a.family !== first.family);
				for (let i = 0; i < Math.max(same.length, other.length); i++) {
					if (i < same.length) ordered.push(same[i]);
					if (i < other.length) ordered.push(other[i]);
				}
				addresses = ordered;
				this.autoSelectFamilyAttemptedAddresses = [];
			}
			this.#attempt(addresses, 0, port, [], attemptTimeout);
		});
	}

	#attempt(addresses: { address: string; family: number }[], index: number, port: number, errors: Dynamic[], attemptTimeout: number): void {
		const { address } = addresses[index];
		this.autoSelectFamilyAttemptedAddresses?.push(`${address}:${port}`);
		const remaining = addresses.length - index - 1;
		this.#connectTo(address, port, false, errors, remaining > 0 ? () => this.#attempt(addresses, index + 1, port, errors, attemptTimeout) : null);
		if (remaining > 0 && this.connecting && this.#fd >= 0) {
			this.#connectTimer = setTimeout(() => {
				this.#connectTimer = null;
				if (!this.connecting) return;
				const err: Dynamic = exceptionWithHostPort(errnoCodes.ETIMEDOUT, "connect", address, port);
				errors.push(err);
				this.#closeHandle();
				this.#attempt(addresses, index + 1, port, errors, attemptTimeout);
			}, attemptTimeout);
			this.#connectTimer.unref();
		}
	}

	#clearConnectTimer(): void {
		if (this.#connectTimer !== null) {
			clearTimeout(this.#connectTimer);
			this.#connectTimer = null;
		}
	}

	/** Starts a connection; `next` tries the following address after a failure. */
	#connectTo(address: string, port: number, unix: boolean, errors: Dynamic[], next: (() => void) | null = null): void {
		this.#clearConnectTimer();
		const fd = unix ? native.connectUnix(address) : native.connect(address, port);
		if (fd < 0) {
			this.#connectFailed(-fd, address, port, errors, next);
			return;
		}
		this.#attach(fd);
		this.#connectAddress = [address, port, errors, next];
		this.#setEvents(this.#interest());
	}

	#connectFailed(errno: number, address: string, port: number, errors: Dynamic[], next: (() => void) | null): void {
		const err = exceptionWithHostPort(errno, "connect", address, port);
		errors.push(err);
		if (next !== null) {
			next();
			return;
		}
		if (errors.length > 1) {
			const aggregate: Dynamic = new AggregateError(errors, "");
			aggregate.code = errors[0].code;
			this.destroy(aggregate);
		} else {
			this.destroy(err);
		}
	}

	#connected(): void {
		const [address, port, errors, next] = this.#connectAddress;
		const status = native.socketError(this.#fd);
		if (status !== 0) {
			this.#closeHandle();
			this.#connectFailed(-status, address, port, errors, next);
			return;
		}
		this.#clearConnectTimer();
		this.#connectAddress = null;
		this.connecting = false;
		this._sockname = null;
		this.#setEvents(this.#interest());
		this.emit("connect");
		this.emit("ready");
		if (this.readable && !this.isPaused()) this.read(0);
	}

	// --- options and properties ------------------------------------------------------------

	setNoDelay(enable?: boolean): this {
		const on = enable === undefined ? true : !!enable;
		this[kSetNoDelay] = on;
		if (this.#fd >= 0) native.setNoDelay(this.#fd, on);
		return this;
	}

	setKeepAlive(enable?: boolean, initialDelayMsecs?: number): this {
		const on = !!enable;
		const delay = ~~((initialDelayMsecs ?? 0) / 1000);
		this[kSetKeepAlive] = on;
		this[kSetKeepAliveInitialDelay] = delay;
		if (this.#fd >= 0) native.setKeepAlive(this.#fd, on, delay);
		return this;
	}

	setTimeout(msecs: number, callback?: () => void): this {
		if (typeof msecs !== "number" || !(msecs >= 0)) throw invalidArgType("msecs", "number", msecs);
		this.timeout = msecs;
		if (this[kTimeout] !== null) {
			clearTimeout(this[kTimeout]);
			this[kTimeout] = null;
		}
		if (msecs === 0) {
			if (callback !== undefined) this.removeListener("timeout", callback);
		} else {
			const timer = setTimeout(() => this.#onTimeout(), msecs);
			timer.unref();
			this[kTimeout] = timer;
			if (callback !== undefined) this.once("timeout", callback);
		}
		return this;
	}

	#onTimeout(): void {
		if (this[kTimeout] === null) return;
		this[kTimeout] = null;
		this.emit("timeout");
	}

	/** Restarts the idle timer (`_unrefTimer`): reads and writes do. */
	_unrefTimer(): void {
		if (this[kTimeout] !== null) this[kTimeout].refresh();
	}

	address(): Dynamic {
		if (this.#fd < 0) return {};
		const local = native.localAddress(this.#fd);
		if (typeof local === "number") return {};
		if (local[2] === 0) return local[0];
		return { address: local[0], family: familyName(local[2]), port: local[1] };
	}

	#peer(): Dynamic {
		if (this._peername === null && this.#fd >= 0 && !this.connecting) {
			const remote = native.remoteAddress(this.#fd);
			if (typeof remote !== "number") this._peername = remote[2] === 0 ? { address: remote[0] } : { address: remote[0], family: familyName(remote[2]), port: remote[1] };
		}
		return this._peername;
	}

	#local(): Dynamic {
		if (this._sockname === null && this.#fd >= 0) {
			const local = native.localAddress(this.#fd);
			if (typeof local !== "number") this._sockname = local[2] === 0 ? { address: local[0] } : { address: local[0], family: familyName(local[2]), port: local[1] };
		}
		return this._sockname;
	}

	get remoteAddress(): string | undefined {
		return this.#peer()?.address;
	}

	get remoteFamily(): string | undefined {
		return this.#peer()?.family;
	}

	get remotePort(): number | undefined {
		return this.#peer()?.port;
	}

	get localAddress(): string | undefined {
		return this.#local()?.address;
	}

	get localPort(): number | undefined {
		return this.#local()?.port;
	}

	get localFamily(): string | undefined {
		return this.#local()?.family;
	}

	get bytesRead(): number {
		return this[kBytesRead];
	}

	get bytesWritten(): number {
		let bytes = this[kBytesWritten];
		const state = this._writableState;
		const data = this._pendingData;
		const encoding = this._pendingEncoding;
		const pending = this.#pending;
		if (pending !== null) bytes += pending.bytes.length - pending.offset;
		for (const entry of state.getBuffer()) {
			if (entry === null) continue;
			bytes += entry.chunk instanceof Uint8Array ? entry.chunk.length : Buffer.byteLength(entry.chunk, entry.encoding);
		}
		if (Array.isArray(data)) {
			for (const entry of data) bytes += entry.chunk instanceof Uint8Array ? entry.chunk.length : Buffer.byteLength(entry.chunk, entry.encoding);
		} else if (data) {
			bytes += data instanceof Uint8Array ? data.length : Buffer.byteLength(data, encoding);
		}
		return bytes;
	}

	get pending(): boolean {
		return this.#fd < 0 || this.connecting;
	}

	get readyState(): string {
		if (this.connecting) return "opening";
		if (this.readable && this.writable) return "open";
		if (this.readable && !this.writable) return "readOnly";
		if (!this.readable && this.writable) return "writeOnly";
		return "closed";
	}

	get bufferSize(): number | undefined {
		return this.#fd >= 0 ? this.writableLength : undefined;
	}

	get _handle(): Dynamic {
		return this.#fd >= 0 ? { fd: this.#fd } : null;
	}

	get _connecting(): boolean {
		return this.connecting;
	}

	ref(): this {
		this.#refed = true;
		this.#setEvents(this.#events);
		return this;
	}

	unref(): this {
		this.#refed = false;
		this.#setEvents(this.#events);
		return this;
	}
}

// ---------------------------------------------------------------------------------------
// Server.
// ---------------------------------------------------------------------------------------

export class Server extends EventEmitter {
	_connections = 0;
	_handle: { fd: number } | null = null;
	_usingWorkers = false;
	_workers: Dynamic[] = [];
	_unref = false;
	_pipeName: string | undefined;
	allowHalfOpen: boolean;
	pauseOnConnect: boolean;
	noDelay: boolean;
	keepAlive: boolean;
	keepAliveInitialDelay: number;
	highWaterMark: number | undefined;
	maxConnections: number | undefined;
	#token = 0;
	#address: Dynamic = null;

	constructor(options?: Dynamic, connectionListener?: Dynamic) {
		super();
		if (typeof options === "function") {
			connectionListener = options;
			options = {};
		} else if (options == null || typeof options === "object") {
			options = { ...options };
		} else {
			throw invalidArgType("options", "Object", options);
		}
		if (typeof connectionListener === "function") this.on("connection", connectionListener);
		this.allowHalfOpen = options.allowHalfOpen || false;
		this.pauseOnConnect = !!options.pauseOnConnect;
		this.noDelay = Boolean(options.noDelay);
		this.keepAlive = Boolean(options.keepAlive);
		this.keepAliveInitialDelay = ~~((options.keepAliveInitialDelay ?? 0) / 1000);
		this.highWaterMark = options.highWaterMark;
	}

	get listening(): boolean {
		return !!this._handle;
	}

	listen(...args: Dynamic[]): this {
		const [normalizedOptions, cb] = _normalizeArgs(args);
		let options = normalizedOptions;
		if (this._handle) throw codedError("ERR_SERVER_ALREADY_LISTEN", "Listen method has been called more than once without closing.");
		if (cb !== null) this.once("listening", cb);
		// `listen()` and `listen(cb)` bind a random port.
		if (args.length === 0 || typeof args[0] === "function") options = { port: 0 };
		const backlogFromArgs = toNumber(args.length > 1 && args[1]) || toNumber(args.length > 2 && args[2]);
		const requested = options.backlog || backlogFromArgs;
		const backlog = typeof requested === "number" && requested > 0 ? requested : 511;
		if (typeof options.port === "number" || typeof options.port === "string" || (options.port === undefined && "port" in options)) {
			const port = options.port === undefined ? 0 : validatePort(options.port, "options.port");
			if (options.host) {
				dnsLookup(options.host, { family: options.ipv6Only ? 6 : 0 }, (err: Dynamic, ip: string) => {
					if (err) {
						this.emit("error", err);
						return;
					}
					this.#listenAt(ip, port, backlog, !!options.ipv6Only);
				});
			} else {
				this.#listenAt(null, port, backlog, !!options.ipv6Only);
			}
			return this;
		}
		if (options.path && isPipeName(options.path)) {
			this._pipeName = options.path;
			const fd = native.listenUnix(options.path, backlog);
			this.#listening(fd, options.path, -1);
			return this;
		}
		throw invalidArgValue("options", args[0], 'must have the property "port" or "path"');
	}

	#listenAt(address: string | null, port: number, backlog: number, ipv6Only: boolean): void {
		let fd: number;
		let shown: string;
		if (address === null) {
			fd = native.listen("::", port, backlog, ipv6Only);
			shown = "::";
			if (fd < 0 && !ipv6Only) {
				fd = native.listen("0.0.0.0", port, backlog, false);
				shown = "0.0.0.0";
			}
		} else {
			fd = native.listen(address, port, backlog, ipv6Only);
			shown = address;
		}
		this.#listening(fd, shown, port);
	}

	#listening(fd: number, address: string, port: number): void {
		if (fd < 0) {
			const err = uvExceptionWithHostPort(-fd, "listen", address, port);
			nextTick(() => this.emit("error", err));
			return;
		}
		this._handle = { fd };
		this.#address = null;
		this.#token = io.watch(fd, READABLE, () => this.#accept());
		if (this._unref) io.setRef(this.#token, false);
		nextTick(() => {
			if (this._handle !== null) this.emit("listening");
		});
	}

	#accept(): void {
		for (;;) {
			const handle = this._handle;
			if (handle === null) return;
			const fd = native.accept(handle.fd);
			if (fd < 0) {
				const errno = -fd;
				if (errno === EAGAIN || errno === EWOULDBLOCK) return;
				if (errno === ECONNABORTED || errno === EINTR) continue;
				this.emit("error", errnoException(errno, "accept"));
				if (errno === EMFILE || errno === ENFILE) return;
				return;
			}
			if (this.maxConnections !== undefined && this._connections >= this.maxConnections) {
				io.close(fd);
				this.emit("drop", undefined);
				continue;
			}
			const socket = new Socket({
				fd,
				allowHalfOpen: this.allowHalfOpen,
				pauseOnConnect: this.pauseOnConnect,
				readable: true,
				writable: true,
				noDelay: this.noDelay,
				keepAlive: this.keepAlive,
				keepAliveInitialDelay: this.keepAliveInitialDelay * 1000,
				readableHighWaterMark: this.highWaterMark,
				writableHighWaterMark: this.highWaterMark,
			});
			this._connections++;
			socket.server = this;
			socket._server = this;
			this.emit("connection", socket);
		}
	}

	address(): Dynamic {
		const handle = this._handle;
		if (handle === null) return null;
		if (this._pipeName) return this._pipeName;
		if (this.#address === null) {
			const local = native.localAddress(handle.fd);
			if (typeof local === "number") throw errnoException(-local, "address");
			this.#address = { address: local[0], family: familyName(local[2]), port: local[1] };
		}
		return this.#address;
	}

	close(cb?: Callback): this {
		if (typeof cb === "function") {
			if (!this._handle) {
				this.once("close", () => cb(codedError("ERR_SERVER_NOT_RUNNING", "Server is not running.")));
			} else {
				this.once("close", cb);
			}
		}
		const handle = this._handle;
		if (handle !== null) {
			io.unwatch(this.#token);
			this.#token = 0;
			io.close(handle.fd);
			this._handle = null;
		}
		this._emitCloseIfDrained();
		return this;
	}

	_emitCloseIfDrained(): void {
		if (this._handle || this._connections) return;
		nextTick(() => this.emit("close"));
	}

	getConnections(cb: (err: Dynamic, count: number) => void): this {
		nextTick(cb, null, this._connections);
		return this;
	}

	ref(): this {
		this._unref = false;
		if (this.#token !== 0) io.setRef(this.#token, true);
		return this;
	}

	unref(): this {
		this._unref = true;
		if (this.#token !== 0) io.setRef(this.#token, false);
		return this;
	}

	[Symbol.asyncDispose](): Promise<void> {
		const { promise, resolve, reject } = Promise.withResolvers<void>();
		if (!this._handle) resolve();
		else this.close(err => (err ? reject(err) : resolve()));
		return promise;
	}

	[EventEmitter.captureRejectionSymbol](err: Dynamic, event: string, sock: Dynamic): void {
		if (event === "connection") sock.destroy(err);
		else this.emit("error", err);
	}
}

export function createServer(options?: Dynamic, connectionListener?: Dynamic): Server {
	return new Server(options, connectionListener);
}

export function connect(...args: Dynamic[]): Socket {
	const normalized = _normalizeArgs(args);
	const [options] = normalized;
	const socket = new Socket(options);
	if (options.timeout) socket.setTimeout(options.timeout);
	return socket.connect(normalized);
}

export { connect as createConnection, Socket as Stream };

export default {
	Server,
	Socket,
	Stream: Socket,
	connect,
	createConnection: connect,
	createServer,
	isIP,
	isIPv4,
	isIPv6,
	_normalizeArgs,
	getDefaultAutoSelectFamily,
	setDefaultAutoSelectFamily,
	getDefaultAutoSelectFamilyAttemptTimeout,
	setDefaultAutoSelectFamilyAttemptTimeout,
};
