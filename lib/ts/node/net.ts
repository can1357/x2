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
import { Duplex, addAbortSignal } from "node:stream";
import { lookup as dnsLookup } from "node:dns";
import { codedError, invalidArgType, invalidArgValue, uvErrmapGet } from "internal:errors";
import { isIP, isIPv4, isIPv6 } from "internal:ip";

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

const kSocketState = Symbol("kSocketState");
const kServerState = Symbol("kServerState");
const kAcceptedSocketOptions = Symbol("kAcceptedSocketOptions");

const defaultSocketOptions = { __proto__: null, allowHalfOpen: false, emitClose: false, autoDestroy: true, decodeStrings: false };
const duplexWrite = Duplex.prototype.write;
const duplexPush = Duplex.prototype.push;
const duplexResume = Duplex.prototype.resume;

interface ConnectingWrite {
	writev: boolean;
	data: Dynamic;
	encoding: string;
	cb: Callback;
}

interface PendingWrite {
	bytes: Uint8Array;
	offset: number;
	cb: Callback;
}

class SocketState {
	fd = -1;
	token = 0;
	events = 0;
	refed = true;
	active = true;
	reading = false;
	readEnded = false;
	pending: PendingWrite | null = null;
	connectingWrite: ConnectingWrite | null = null;
	connectTimer: Dynamic = null;
	connectAddress: Dynamic = null;
	bytesRead = 0;
	bytesWritten = 0;
	setNoDelay = false;
	setKeepAlive = false;
	setKeepAliveInitialDelay = 0;
	timeout: Dynamic = null;
}

class ServerState {
	token = 0;
	address: Dynamic = null;
}

function socketAttach(sock: Socket, st: SocketState, fd: number): void {
	st.fd = fd;
	st.readEnded = false;
	if (st.setNoDelay) native.setNoDelay(fd, true);
	if (st.setKeepAlive) native.setKeepAlive(fd, true, st.setKeepAliveInitialDelay);
}

function socketInterest(sock: Socket, st: SocketState): number {
	let events = 0;
	if (sock.connecting || st.pending !== null) events |= WRITABLE;
	if (st.reading && !sock.connecting) events |= READABLE;
	return events;
}

function socketSetEvents(sock: Socket, st: SocketState, events: number): void {
	if (st.fd < 0) return;
	if (st.token === 0) {
		if (events === 0) return;
		st.events = events;
		st.token = io.watch(st.fd, events, (bits: number) => socketOnReady(sock, st, bits));
		st.active = true;
	} else if (events !== st.events) {
		st.events = events;
		io.setEvents(st.token, events);
	}
	const active = st.refed && events !== 0;
	if (active !== st.active) {
		st.active = active;
		io.setRef(st.token, active);
	}
}

function socketOnReady(sock: Socket, st: SocketState, bits: number): void {
	if (st.fd < 0) return;
	if (sock.connecting) {
		if (bits & (WRITABLE | ERROR | HANGUP)) socketConnected(sock, st);
		return;
	}
	if (st.reading && bits & (READABLE | HANGUP | ERROR)) socketReadLoop(sock, st);
	if (st.fd >= 0 && st.pending !== null && bits & (WRITABLE | ERROR | HANGUP)) socketFlush(sock, st);
}

function socketCloseHandle(st: SocketState): boolean {
	const fd = st.fd;
	if (fd < 0) return false;
	st.fd = -1;
	if (st.token !== 0) {
		io.unwatch(st.token);
		st.token = 0;
	}
	st.events = 0;
	st.reading = false;
	io.close(fd);
	return true;
}

function socketReadLoop(sock: Socket, st: SocketState): void {
	const rs = sock._readableState;
	for (let round = 0; round < 64; round++) {
		let slab = pool;
		let offset = poolOffset;
		let room = slab === null ? 0 : slab.length - offset;
		if (slab === null || room < MIN_READ) {
			pool = slab = Buffer.allocUnsafe(POOL_SIZE);
			poolOffset = offset = 0;
			room = slab.length;
		}
		const got = native.readInto(st.fd, slab, offset, room);
		if (got > 0) {
			poolOffset = (offset + got + 7) & ~7;
			st.bytesRead += got;
			if (st.timeout !== null) st.timeout.refresh();
			const chunk = offset === 0 && got === room ? slab : new Buffer(slab.buffer, slab.byteOffset + offset, got);
			if (
				rs.flowing === true &&
				rs.length === 0 &&
				rs.decoder === null &&
				!rs.objectMode &&
				!rs.ended &&
				!rs.destroyed &&
				!rs.errored &&
				rs.paused !== true &&
				sock.push === duplexPush &&
				sock.listenerCount("data") > 0
			) {
				rs.reading = false;
				rs.dataEmitted = true;
				if (rs.multiAwaitDrain) rs.awaitDrainWriters.clear();
				else rs.awaitDrainWriters = null;
				sock.emit("data", chunk);
				if (st.fd < 0 || !st.reading) return;
				if (rs.flowing === false || rs.paused === true || (rs.length >= rs.highWaterMark && rs.length > 0)) {
					st.reading = false;
					socketSetEvents(sock, st, socketInterest(sock, st));
					return;
				}
				rs.reading = true;
			} else if (!sock.push(chunk)) {
				st.reading = false;
				socketSetEvents(sock, st, socketInterest(sock, st));
				return;
			}
			if (st.fd < 0 || !st.reading) return;
			if (got < room) return;
		} else if (got === 0) {
			st.reading = false;
			st.readEnded = true;
			socketSetEvents(sock, st, socketInterest(sock, st));
			if (!sock.readableEnded) sock.push(null);
			sock.read(0);
			return;
		} else {
			const errno = -got;
			if (errno === EAGAIN || errno === EWOULDBLOCK || errno === EINTR) return;
			sock.destroy(errnoException(errno, "read"));
			return;
		}
	}
}

function socketFlush(sock: Socket, st: SocketState): void {
	const pending = st.pending as PendingWrite;
	const { bytes } = pending;
	const length = bytes.length;
	while (pending.offset < length) {
		const written = native.send(st.fd, bytes, pending.offset);
		if (written === 0) return;
		if (written < 0) {
			const errno = -written;
			if (errno === EAGAIN || errno === EWOULDBLOCK) return;
			st.pending = null;
			socketSetEvents(sock, st, socketInterest(sock, st));
			pending.cb(errnoException(errno, "write"));
			return;
		}
		pending.offset += written;
		st.bytesWritten += written;
	}
	st.pending = null;
	socketSetEvents(sock, st, socketInterest(sock, st));
	pending.cb();
}

function socketClearConnectTimer(st: SocketState): void {
	if (st.connectTimer !== null) {
		clearTimeout(st.connectTimer);
		st.connectTimer = null;
	}
}

function socketConnectFailed(sock: Socket, errno: number, address: string, port: number, errors: Dynamic[], next: (() => void) | null): void {
	const err = exceptionWithHostPort(errno, "connect", address, port);
	errors.push(err);
	if (next !== null) {
		next();
		return;
	}
	if (errors.length > 1) {
		const aggregate: Dynamic = new AggregateError(errors, "");
		aggregate.code = errors[0].code;
		sock.destroy(aggregate);
	} else {
		sock.destroy(err);
	}
}

function socketConnectTo(sock: Socket, st: SocketState, address: string, port: number, unix: boolean, errors: Dynamic[], next: (() => void) | null = null): void {
	socketClearConnectTimer(st);
	const fd = unix ? native.connectUnix(address) : native.connect(address, port);
	if (fd < 0) {
		socketConnectFailed(sock, -fd, address, port, errors, next);
		return;
	}
	socketAttach(sock, st, fd);
	st.connectAddress = [address, port, errors, next];
	socketSetEvents(sock, st, socketInterest(sock, st));
}

function socketAttempt(sock: Socket, st: SocketState, addresses: { address: string; family: number }[], index: number, port: number, errors: Dynamic[], attemptTimeout: number): void {
	const { address } = addresses[index];
	sock.autoSelectFamilyAttemptedAddresses?.push(`${address}:${port}`);
	const remaining = addresses.length - index - 1;
	socketConnectTo(sock, st, address, port, false, errors, remaining > 0 ? () => socketAttempt(sock, st, addresses, index + 1, port, errors, attemptTimeout) : null);
	if (remaining > 0 && sock.connecting && st.fd >= 0) {
		st.connectTimer = setTimeout(() => {
			st.connectTimer = null;
			if (!sock.connecting) return;
			const err: Dynamic = exceptionWithHostPort(errnoCodes.ETIMEDOUT, "connect", address, port);
			errors.push(err);
			socketCloseHandle(st);
			socketAttempt(sock, st, addresses, index + 1, port, errors, attemptTimeout);
		}, attemptTimeout);
		st.connectTimer.unref();
	}
}

function socketLookupAndConnect(sock: Socket, st: SocketState, options: Dynamic): void {
	const { localAddress, localPort } = options;
	if (localAddress || localPort) throw codedError("ERR_FEATURE_UNAVAILABLE_ON_PLATFORM", "Binding a client socket to a local address is not supported");
	const host = options.host || "localhost";
	let { port } = options;
	if (typeof host !== "string") throw invalidArgType("options.host", "string", host);
	if (port === undefined) throw codedError("ERR_MISSING_ARGS", 'The "options" or "port" or "path" argument must be specified', TypeError);
	if (typeof port !== "number" && typeof port !== "string") throw invalidArgType("options.port", ["number", "string"], port);
	port = validatePort(port);
	sock._host = host;
	const addressType = isIP(host);
	if (addressType) {
		nextTick(() => {
			if (sock.connecting) socketConnectTo(sock, st, host, port, false, []);
		});
		return;
	}
	if (options.lookup != null && typeof options.lookup !== "function") throw invalidArgType("options.lookup", "Function", options.lookup);
	const lookup = options.lookup || dnsLookup;
	const autoSelectFamily = options.autoSelectFamily ?? autoSelectFamilyDefault;
	const dnsOpts: Dynamic = { family: options.family ? +options.family : 0, hints: options.hints || 0, all: autoSelectFamily };
	const attemptTimeout = options.autoSelectFamilyAttemptTimeout ?? autoSelectFamilyAttemptTimeoutDefault;
	lookup(host, dnsOpts, (err: Dynamic, ip: Dynamic, family: Dynamic) => {
		if (!sock.connecting) return;
		if (err) {
			sock.emit("lookup", err, ip, family, host);
			sock.destroy(err);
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
			sock.destroy(e);
			return;
		}
		const first = addresses[0];
		sock.emit("lookup", null, first.address, first.family, host);
		if (addresses.length > 1) sock.autoSelectFamilyAttemptedAddresses = [];
		if (addresses.length > 2) {
			const ordered: { address: string; family: number }[] = [];
			const firstFamily = first.family;
			const same: { address: string; family: number }[] = [];
			const other: { address: string; family: number }[] = [];
			for (let i = 0; i < addresses.length; i++) {
				const a = addresses[i];
				if (a.family === firstFamily) same.push(a);
				else other.push(a);
			}
			const maxLen = same.length > other.length ? same.length : other.length;
			for (let i = 0; i < maxLen; i++) {
				if (i < same.length) ordered.push(same[i]);
				if (i < other.length) ordered.push(other[i]);
			}
			addresses = ordered;
		}
		socketAttempt(sock, st, addresses, 0, port, [], attemptTimeout);
	});
}

function socketConnected(sock: Socket, st: SocketState): void {
	const [address, port, errors, next] = st.connectAddress;
	const status = native.socketError(st.fd);
	if (status !== 0) {
		socketCloseHandle(st);
		socketConnectFailed(sock, -status, address, port, errors, next);
		return;
	}
	socketClearConnectTimer(st);
	st.connectAddress = null;
	sock.connecting = false;
	sock._sockname = null;
	// Let the initial read and pending write install their interest before dropping the
	// connect watch. Most sockets go directly from WRITABLE to READABLE.
	try {
		sock.emit("connect");
		sock.emit("ready");
		if (sock.readable && !sock.isPaused()) sock.read(0);
	} finally {
		socketSetEvents(sock, st, socketInterest(sock, st));
	}
}

function socketOnTimeout(sock: Socket, st: SocketState): void {
	if (st.timeout === null) return;
	st.timeout = null;
	sock.emit("timeout");
}

function socketPeer(sock: Socket, st: SocketState): Dynamic {
	if (sock._peername === null && st.fd >= 0 && !sock.connecting) {
		const remote = native.remoteAddress(st.fd);
		if (typeof remote !== "number") sock._peername = remote[2] === 0 ? { address: remote[0] } : { address: remote[0], family: familyName(remote[2]), port: remote[1] };
	}
	return sock._peername;
}

function socketLocal(sock: Socket, st: SocketState): Dynamic {
	if (sock._sockname === null && st.fd >= 0) {
		const local = native.localAddress(st.fd);
		if (typeof local !== "number") sock._sockname = local[2] === 0 ? { address: local[0] } : { address: local[0], family: familyName(local[2]), port: local[1] };
	}
	return sock._sockname;
}

function serverListenAt(srv: Server, st: ServerState, address: string | null, port: number, backlog: number, ipv6Only: boolean): void {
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
	serverListening(srv, st, fd, shown, port);
}

function serverListening(srv: Server, st: ServerState, fd: number, address: string, port: number): void {
	if (fd < 0) {
		const err = uvExceptionWithHostPort(-fd, "listen", address, port);
		nextTick(() => srv.emit("error", err));
		return;
	}
	srv._handle = { fd };
	st.address = null;
	st.token = io.watch(fd, READABLE, () => serverAccept(srv));
	if (srv._unref) io.setRef(st.token, false);
	nextTick(() => {
		if (srv._handle !== null) srv.emit("listening");
	});
}

function serverAccept(srv: Server): void {
	for (;;) {
		const handle = srv._handle;
		if (handle === null) return;
		const fd = native.accept(handle.fd);
		if (fd < 0) {
			const errno = -fd;
			if (errno === EAGAIN || errno === EWOULDBLOCK) return;
			if (errno === ECONNABORTED || errno === EINTR) continue;
			srv.emit("error", errnoException(errno, "accept"));
			return;
		}
		if (srv.maxConnections !== undefined && srv._connections >= srv.maxConnections) {
			io.close(fd);
			srv.emit("drop", undefined);
			continue;
		}
		const socket = new Socket({
			__proto__: null,
			[kAcceptedSocketOptions]: true,
			fd,
			allowHalfOpen: !!srv.allowHalfOpen,
			pauseOnConnect: srv.pauseOnConnect,
			emitClose: false,
			autoDestroy: true,
			decodeStrings: false,
			noDelay: srv.noDelay,
			keepAlive: srv.keepAlive,
			keepAliveInitialDelay: srv.keepAliveInitialDelay * 1000,
			readableHighWaterMark: srv.highWaterMark,
			writableHighWaterMark: srv.highWaterMark,
		});
		srv._connections++;
		socket.server = srv;
		socket._server = srv;
		srv.emit("connection", socket);
	}
}

function writeOnConnect(this: Socket): void {
	const st = this[kSocketState];
	const pending = st.connectingWrite;
	st.connectingWrite = null;
	this.removeListener("close", writeOnClose);
	if (pending !== null) this._writeGeneric(pending.writev, pending.data, pending.encoding, pending.cb);
}

function writeOnClose(this: Socket): void {
	const st = this[kSocketState];
	const pending = st.connectingWrite;
	st.connectingWrite = null;
	this.removeListener("connect", writeOnConnect);
	if (pending !== null) pending.cb(errSocketClosedBeforeConnection());
}

function emitSocketClose(socket: Socket, hadError: boolean): void {
	socket.emit("close", hadError);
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
	[kSocketState]: SocketState;

	constructor(options?: Dynamic) {
		let opts: Dynamic;
		let signal: Dynamic = undefined;
		if (options === undefined || typeof options === "number") {
			opts = defaultSocketOptions;
		} else if (options[kAcceptedSocketOptions]) {
			opts = options;
		} else {
			opts = {
				allowHalfOpen: !!options.allowHalfOpen,
				emitClose: false,
				autoDestroy: true,
				decodeStrings: false,
				readable: options.readable,
				writable: options.writable,
				objectMode: options.objectMode,
				readableObjectMode: options.readableObjectMode,
				writableObjectMode: options.writableObjectMode,
				highWaterMark: options.highWaterMark,
				readableHighWaterMark: options.readableHighWaterMark,
				writableHighWaterMark: options.writableHighWaterMark,
				defaultEncoding: options.defaultEncoding,
				encoding: options.encoding,
				read: options.read,
				write: options.write,
				writev: options.writev,
				final: options.final,
				destroy: options.destroy,
				construct: options.construct,
			};
			signal = options.signal;
		}
		super(opts);
		const st = new SocketState();
		this[kSocketState] = st;
		if (options && typeof options === "object") {
			if (options.noDelay) st.setNoDelay = true;
			if (options.keepAlive) {
				st.setKeepAlive = true;
				st.setKeepAliveInitialDelay = ~~(options.keepAliveInitialDelay / 1000);
			}
		}
		this.on("end", onReadableStreamEnd);
		const fd = typeof options === "number" ? options : options?.fd;
		if (typeof fd === "number" && fd >= 0) {
			socketAttach(this, st, fd);
			if (options?.readable !== false) {
				if (options?.pauseOnConnect) this.readableFlowing = false;
				else if (!options?.manualStart) this.read(0);
			}
		}
		if (signal) addAbortSignal(signal, this);
	}

	_read(_n: number): void {
		const st = this[kSocketState];
		if (this.connecting || st.fd < 0) {
			if (this.connecting) this.once("connect", () => this._read(_n));
			return;
		}
		if (st.readEnded || st.reading) return;
		st.reading = true;
		socketSetEvents(this, st, socketInterest(this, st));
	}

	_onFastResume(): boolean {
		const st = this[kSocketState];
		if (
			this.connecting ||
			st.fd < 0 ||
			st.readEnded ||
			this._read !== Socket.prototype._read ||
			this.resume !== duplexResume
		) {
			return false;
		}
		if (!st.reading) {
			st.reading = true;
			this._readableState.reading = true;
			socketSetEvents(this, st, socketInterest(this, st));
		}
		return true;
	}

	// --- writing ---------------------------------------------------------------------------

	write(chunk: Dynamic, encoding?: Dynamic, cb?: Dynamic): boolean {
		const st = this[kSocketState];
		const ws = this._writableState;
		if (
			!this.connecting &&
			!this.destroyed &&
			st.fd >= 0 &&
			st.pending === null &&
			!ws.corked &&
			ws.length === 0 &&
			ws.pendingcb === 0 &&
			!ws.writing &&
			!ws.ending &&
			!ws.ended &&
			!ws.errored &&
			!ws.objectMode &&
			ws.constructed &&
			this._write === Socket.prototype._write
		) {
			let callback: Dynamic = cb;
			let enc: Dynamic = encoding;
			if (typeof enc === "function") {
				callback = enc;
				enc = undefined;
			}
			if (typeof chunk === "string") {
				const effEnc = enc || ws.defaultEncoding;
				if (effEnc === "utf8" || effEnc === "utf-8" || effEnc === "latin1" || effEnc === "binary") {
					const len = chunk.length;
					if (len === 0) {
						if (st.timeout !== null) st.timeout.refresh();
						if (typeof callback === "function") nextTick(callback, null);
						return true;
					}
					if (len < ws.highWaterMark) {
						const written = native.sendStr(st.fd, chunk, effEnc === "latin1" || effEnc === "binary");
						if (typeof written === "number") {
							if (st.timeout !== null) st.timeout.refresh();
							if (written === len) {
								st.bytesWritten += written;
								if (typeof callback === "function") nextTick(callback, null);
								return true;
							}
							if (written > 0) {
								st.bytesWritten += written;
								return duplexWrite.call(this, chunk.slice(written), effEnc, callback);
							}
						}
					}
				}
			} else if (chunk instanceof Buffer || chunk instanceof Uint8Array) {
				const len = chunk.byteLength;
				if (len === 0) {
					if (st.timeout !== null) st.timeout.refresh();
					if (typeof callback === "function") nextTick(callback, null);
					return true;
				}
				if (len < ws.highWaterMark) {
					const written = native.send(st.fd, chunk, 0);
					if (st.timeout !== null) st.timeout.refresh();
					if (written === len) {
						st.bytesWritten += written;
						if (typeof callback === "function") nextTick(callback, null);
						return true;
					}
					if (written > 0) {
						st.bytesWritten += written;
						const rem = new Buffer(chunk.buffer, chunk.byteOffset + written, len - written);
						return duplexWrite.call(this, rem, callback);
					}
				}
			}
		}
		return duplexWrite.call(this, chunk, encoding, cb);
	}

	_writeGeneric(writev: boolean, data: Dynamic, encoding: string, cb: Callback): void {
		const st = this[kSocketState];
		if (this.connecting) {
			this._pendingData = data;
			this._pendingEncoding = encoding;
			st.connectingWrite = { writev, data, encoding, cb };
			this.once("connect", writeOnConnect);
			this.once("close", writeOnClose);
			return;
		}
		this._pendingData = null;
		this._pendingEncoding = "";
		if (st.fd < 0) {
			cb(errSocketClosed());
			return;
		}
		if (st.timeout !== null) st.timeout.refresh();
		let bytes: Uint8Array;
		if (!writev && typeof data === "string") {
			if (data.length === 0) {
				cb();
				return;
			}
			const enc = encoding || "utf8";
			if (enc === "utf8" || enc === "utf-8" || enc === "latin1" || enc === "binary") {
				const written = native.sendStr(st.fd, data, enc === "latin1" || enc === "binary");
				if (typeof written === "number") {
					if (written === data.length) {
						st.bytesWritten += written;
						cb();
						return;
					}
					if (written < 0 && -written !== EAGAIN && -written !== EWOULDBLOCK) {
						cb(errnoException(-written, "write"));
						return;
					}
					bytes = Buffer.from(data, enc);
					const offset = written > 0 ? written : 0;
					st.bytesWritten += offset;
					st.pending = { bytes, offset, cb };
					socketSetEvents(this, st, socketInterest(this, st));
					return;
				}
			}
			bytes = Buffer.from(data, encoding);
		} else if (writev) {
			let allStrings = true;
			let latin1 = false;
			let previous = "";
			for (let i = 0; i < data.length; i++) {
				const { chunk, encoding } = data[i];
				if (typeof chunk !== "string") {
					allStrings = false;
					break;
				}
				if (!chunk) continue;
				const narrow = encoding === "latin1" || encoding === "binary";
				if ((!narrow && encoding && encoding !== "utf8" && encoding !== "utf-8") ||
					(previous && (narrow !== latin1 ||
						(!narrow && (previous.charCodeAt(previous.length - 1) & 0xfc00) === 0xd800 &&
							(chunk.charCodeAt(0) & 0xfc00) === 0xdc00)))) {
					// Mixed encodings and split surrogates must be encoded separately.
					allStrings = false;
					break;
				}
				latin1 = narrow;
				previous = chunk;
			}
			if (allStrings) {
				let joined = "";
				for (let i = 0; i < data.length; i++) joined += data[i].chunk;
				if (joined.length === 0) {
					cb();
					return;
				}
				const written = native.sendStr(st.fd, joined, latin1);
				if (typeof written === "number") {
					if (written === joined.length) {
						st.bytesWritten += written;
						cb();
						return;
					}
					if (written < 0 && -written !== EAGAIN && -written !== EWOULDBLOCK) {
						cb(errnoException(-written, "write"));
						return;
					}
					bytes = Buffer.from(joined, latin1 ? "latin1" : "utf8");
					const offset = written > 0 ? written : 0;
					st.bytesWritten += offset;
					st.pending = { bytes, offset, cb };
					socketSetEvents(this, st, socketInterest(this, st));
					return;
				}
			}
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
			bytes = data;
		}
		const written = bytes.length === 0 ? 0 : native.send(st.fd, bytes, 0);
		if (written === bytes.length) {
			st.bytesWritten += written;
			cb();
			return;
		}
		if (written < 0 && -written !== EAGAIN && -written !== EWOULDBLOCK) {
			cb(errnoException(-written, "write"));
			return;
		}
		const offset = written > 0 ? written : 0;
		st.bytesWritten += offset;
		st.pending = { bytes, offset, cb };
		socketSetEvents(this, st, socketInterest(this, st));
	}

	_write(data: Dynamic, encoding: string, cb: Callback): void {
		this._writeGeneric(false, data, encoding, cb);
	}

	_writev(chunks: Dynamic[], cb: Callback): void {
		this._writeGeneric(true, chunks, "", cb);
	}

	_final(cb: Callback): void {
		const st = this[kSocketState];
		if (this.connecting) {
			this.once("connect", () => this._final(cb));
			return;
		}
		if (st.fd < 0) {
			cb();
			return;
		}
		const done = io.shutdownWrite(st.fd);
		if (done < 0 && -done !== ENOTCONN) {
			cb(errnoException(-done, "shutdown"));
			return;
		}
		cb();
	}

	// --- destruction -----------------------------------------------------------------------

	_destroy(exception: Dynamic, cb: Callback): void {
		const st = this[kSocketState];
		if (st.timeout !== null) {
			clearTimeout(st.timeout);
			st.timeout = null;
		}
		socketClearConnectTimer(st);
		this.connecting = false;
		const pending = st.pending;
		st.pending = null;
		// Settle the partially sent write so the writable state releases its queue.
		if (pending !== null) pending.cb(errSocketClosed());
		const closed = socketCloseHandle(st);
		cb(exception);
		if (closed) callSoon(emitSocketClose, this, !!exception);
		else nextTick(emitSocketClose, this, !!exception);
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
		const st = this[kSocketState];
		let normalized: Dynamic[];
		if (Array.isArray(args[0]) && args[0].length === 2 && typeof args[0][0] === "object") normalized = args[0];
		else normalized = _normalizeArgs(args);
		const [options, cb] = normalized;
		if (this.write !== Socket.prototype.write) this.write = Socket.prototype.write;
		if (this.destroyed) {
			this._peername = null;
			this._sockname = null;
			st.readEnded = false;
			this._undestroy();
		}
		if (cb !== null) this.once("connect", cb);
		if (st.fd >= 0 || this.connecting) throw codedError("ERR_SOCKET_CONNECTION_IN_PROGRESS", "Socket connection already in progress");
		if (options.noDelay) st.setNoDelay = true;
		if (options.keepAlive) {
			st.setKeepAlive = true;
			st.setKeepAliveInitialDelay = ~~((options.keepAliveInitialDelay ?? 0) / 1000);
		}
		const { path } = options;
		this.connecting = true;
		if (path) {
			if (typeof path !== "string") throw invalidArgType("options.path", "string", path);
			socketConnectTo(this, st, path, 0, true, []);
		} else {
			socketLookupAndConnect(this, st, options);
		}
		return this;
	}

	// --- options and properties ------------------------------------------------------------

	setNoDelay(enable?: boolean): this {
		const st = this[kSocketState];
		const on = enable === undefined ? true : !!enable;
		if (st.setNoDelay !== on) {
			st.setNoDelay = on;
			if (st.fd >= 0) native.setNoDelay(st.fd, on);
		}
		return this;
	}

	setKeepAlive(enable?: boolean, initialDelayMsecs?: number): this {
		const st = this[kSocketState];
		const on = !!enable;
		const delay = ~~((initialDelayMsecs ?? 0) / 1000);
		if (st.fd < 0 || st.setKeepAlive !== on || (on && st.setKeepAliveInitialDelay !== delay)) {
			st.setKeepAlive = on;
			st.setKeepAliveInitialDelay = delay;
			if (st.fd >= 0) native.setKeepAlive(st.fd, on, delay);
		}
		return this;
	}

	setTimeout(msecs: number, callback?: () => void): this {
		if (this.destroyed) return this;
		if (typeof msecs !== "number" || !(msecs >= 0)) throw invalidArgType("msecs", "number", msecs);
		const st = this[kSocketState];
		if (msecs > 0 && msecs === this.timeout && st.timeout !== null) {
			st.timeout.refresh();
			if (callback !== undefined) this.once("timeout", callback);
			return this;
		}
		this.timeout = msecs;
		if (st.timeout !== null) {
			clearTimeout(st.timeout);
			st.timeout = null;
		}
		if (msecs === 0) {
			if (callback !== undefined) this.removeListener("timeout", callback);
		} else {
			const timer = setTimeout(socketOnTimeout, msecs, this, st);
			timer.unref();
			st.timeout = timer;
			if (callback !== undefined) this.once("timeout", callback);
		}
		return this;
	}

	/** Restarts the idle timer (`_unrefTimer`): reads and writes do. */
	_unrefTimer(): void {
		const st = this[kSocketState];
		if (st.timeout !== null) st.timeout.refresh();
	}

	address(): Dynamic {
		const st = this[kSocketState];
		if (st.fd < 0) return {};
		const local = native.localAddress(st.fd);
		if (typeof local === "number") return {};
		if (local[2] === 0) return local[0];
		return { address: local[0], family: familyName(local[2]), port: local[1] };
	}

	get remoteAddress(): string | undefined {
		return socketPeer(this, this[kSocketState])?.address;
	}

	get remoteFamily(): string | undefined {
		return socketPeer(this, this[kSocketState])?.family;
	}

	get remotePort(): number | undefined {
		return socketPeer(this, this[kSocketState])?.port;
	}

	get localAddress(): string | undefined {
		return socketLocal(this, this[kSocketState])?.address;
	}

	get localPort(): number | undefined {
		return socketLocal(this, this[kSocketState])?.port;
	}

	get localFamily(): string | undefined {
		return socketLocal(this, this[kSocketState])?.family;
	}

	get bytesRead(): number {
		return this[kSocketState].bytesRead;
	}

	get bytesWritten(): number {
		const st = this[kSocketState];
		let bytes = st.bytesWritten;
		const state = this._writableState;
		const data = this._pendingData;
		const encoding = this._pendingEncoding;
		const pending = st.pending;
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
		return this[kSocketState].fd < 0 || this.connecting;
	}

	get readyState(): string {
		if (this.connecting) return "opening";
		if (this.readable && this.writable) return "open";
		if (this.readable && !this.writable) return "readOnly";
		if (!this.readable && this.writable) return "writeOnly";
		return "closed";
	}

	get bufferSize(): number | undefined {
		return this[kSocketState].fd >= 0 ? this.writableLength : undefined;
	}

	get _handle(): Dynamic {
		const fd = this[kSocketState].fd;
		return fd >= 0 ? { fd } : null;
	}

	get _connecting(): boolean {
		return this.connecting;
	}

	ref(): this {
		const st = this[kSocketState];
		st.refed = true;
		socketSetEvents(this, st, st.events);
		return this;
	}

	unref(): this {
		const st = this[kSocketState];
		st.refed = false;
		socketSetEvents(this, st, st.events);
		return this;
	}
}

(Socket.prototype as Dynamic)._fastDataResume = true;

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
	[kServerState]: ServerState;

	constructor(options?: Dynamic, connectionListener?: Dynamic) {
		super();
		if (typeof options === "function") {
			connectionListener = options;
			options = {};
		} else if (options == null) {
			options = {};
		} else if (typeof options !== "object") {
			throw invalidArgType("options", "Object", options);
		}
		this[kServerState] = new ServerState();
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
		const st = this[kServerState];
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
					serverListenAt(this, st, ip, port, backlog, !!options.ipv6Only);
				});
			} else {
				serverListenAt(this, st, null, port, backlog, !!options.ipv6Only);
			}
			return this;
		}
		if (options.path && isPipeName(options.path)) {
			this._pipeName = options.path;
			const fd = native.listenUnix(options.path, backlog);
			serverListening(this, st, fd, options.path, -1);
			return this;
		}
		throw invalidArgValue("options", args[0], 'must have the property "port" or "path"');
	}

	/**
	 * Node's `_listen2` (`setupListenHandle`): listens on the bound descriptor `fd` when one is
	 * given, else binds `address` (`null`: every interface) and `port` now, without a lookup.
	 * `'listening'` follows on the next tick; a bind failure is emitted as `'error'` then.
	 */
	_listen2(address: string | null, port: number, _addressType: number, backlog: number, fd?: number, flags = 0): void {
		const st = this[kServerState];
		if (typeof fd === "number" && fd >= 0) serverListening(this, st, fd, address ?? "", port);
		// Bit 0 of `flags` is libuv's UV_TCP_IPV6ONLY.
		else serverListenAt(this, st, address, port, backlog, (flags & 1) !== 0);
	}

	address(): Dynamic {
		const handle = this._handle;
		if (handle === null) return null;
		if (this._pipeName) return this._pipeName;
		const st = this[kServerState];
		if (st.address === null) {
			const local = native.localAddress(handle.fd);
			if (typeof local === "number") throw errnoException(-local, "address");
			st.address = { address: local[0], family: familyName(local[2]), port: local[1] };
		}
		return st.address;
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
		const st = this[kServerState];
		if (handle !== null) {
			io.unwatch(st.token);
			st.token = 0;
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
		const st = this[kServerState];
		if (st.token !== 0) io.setRef(st.token, true);
		return this;
	}

	unref(): this {
		this._unref = true;
		const st = this[kServerState];
		if (st.token !== 0) io.setRef(st.token, false);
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

export { connect as createConnection, isIP, isIPv4, isIPv6, Socket as Stream };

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
