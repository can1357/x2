// Oracle: `node --no-warnings http2-client.test.ts` and `x2 http2-client.test.ts` print the same stdout.
//
// The peer is raw: this file speaks HTTP/2 frames over a node:net socket and answers with
// fixed byte vectors, so the client under test meets the wire format itself instead of
// another HTTP/2 implementation. Every scenario gets its own connection, which keeps
// stream ids and HPACK dynamic tables fresh and the output deterministic.
import * as net from "node:net";
import http2 from "node:http2";

const FRAME_DATA = 0;
const FRAME_HEADERS = 1;
const FRAME_RST_STREAM = 3;
const FRAME_SETTINGS = 4;
const FRAME_PING = 6;
const FRAME_GOAWAY = 7;
const FRAME_WINDOW_UPDATE = 8;
const FRAME_CONTINUATION = 9;

const FLAG_END_STREAM = 1;
const FLAG_ACK = 1;
const FLAG_END_HEADERS = 4;
const FLAG_PADDED = 8;
const FLAG_PRIORITY = 32;

const SETTINGS_INITIAL_WINDOW_SIZE = 4;
const SETTINGS_MAX_FRAME_SIZE = 5;
const SETTINGS_HEADER_TABLE_SIZE = 1;

/** One frame as it travels: `[type, flags, streamId, payload]`. */
type Frame = [number, number, number, Buffer];

/** Serializes a frame header and payload. */
function frame(type: number, flags: number, streamId: number, payload: Buffer): Buffer {
	const header = Buffer.alloc(9);
	header[0] = (payload.length >>> 16) & 0xff;
	header[1] = (payload.length >>> 8) & 0xff;
	header[2] = payload.length & 0xff;
	header[3] = type;
	header[4] = flags;
	header.writeUInt32BE(streamId, 5);
	return Buffer.concat([header, payload]);
}

/** HPACK literal header field without indexing, name taken from the static table by index. */
function literal(index: number, value: string): Buffer {
	return Buffer.concat([Buffer.from([index]), Buffer.from([value.length]), Buffer.from(value, "latin1")]);
}

/** HPACK literal header field without indexing with a literal name. */
function literalNew(name: string, value: string): Buffer {
	return Buffer.concat([
		Buffer.from([0x00, name.length]),
		Buffer.from(name, "latin1"),
		Buffer.from([value.length]),
		Buffer.from(value, "latin1"),
	]);
}

/** HPACK literal header field with incremental indexing, so a later block can index it. */
function indexedNew(name: string, value: string): Buffer {
	return Buffer.concat([
		Buffer.from([0x40, name.length]),
		Buffer.from(name, "latin1"),
		Buffer.from([value.length]),
		Buffer.from(value, "latin1"),
	]);
}

/** A SETTINGS payload from `[id, value]` pairs. */
function settings(...entries: [number, number][]): Buffer {
	const payload = Buffer.alloc(entries.length * 6);
	entries.forEach(([id, value], index) => {
		payload.writeUInt16BE(id, index * 6);
		payload.writeUInt32BE(value, index * 6 + 2);
	});
	return payload;
}

/**
 * One raw HTTP/2 connection. It acknowledges the client preface and SETTINGS by itself and
 * records every frame it receives; a scenario drives the rest with `nextFrame` and the
 * `send*` helpers.
 */
class RawConnection {
	readonly socket: net.Socket;
	readonly settingsPayload: Buffer;
	#buffer = Buffer.alloc(0);
	#prefaced = false;
	#queue: Frame[] = [];
	#waiters: (() => void)[] = [];

	constructor(socket: net.Socket, settingsPayload: Buffer) {
		this.socket = socket;
		this.settingsPayload = settingsPayload;
		socket.on("data", (chunk: Buffer) => this.#receive(chunk));
		socket.on("error", () => {});
	}

	/** Feeds a chunk into the frame parser, answering the handshake and waking waiters. */
	#receive(chunk: Buffer): void {
		this.#buffer = Buffer.concat([this.#buffer, chunk]);
		if (!this.#prefaced) {
			if (this.#buffer.length < 24) return;
			this.#buffer = this.#buffer.subarray(24);
			this.#prefaced = true;
			this.socket.write(frame(FRAME_SETTINGS, 0, 0, this.settingsPayload));
		}
		while (this.#buffer.length >= 9) {
			const length = (this.#buffer[0] << 16) | (this.#buffer[1] << 8) | this.#buffer[2];
			if (this.#buffer.length < 9 + length) break;
			const received: Frame = [
				this.#buffer[3],
				this.#buffer[4],
				this.#buffer.readUInt32BE(5),
				this.#buffer.subarray(9, 9 + length),
			];
			this.#buffer = this.#buffer.subarray(9 + length);
			if (received[0] === FRAME_SETTINGS && (received[1] & FLAG_ACK) === 0) {
				this.socket.write(frame(FRAME_SETTINGS, FLAG_ACK, 0, Buffer.alloc(0)));
			}
			// A peer that says goodbye has no more streams coming; answer by closing.
			if (received[0] === FRAME_GOAWAY) this.socket.end();
			this.#queue.push(received);
		}
		const waiters = this.#waiters;
		this.#waiters = [];
		for (const wake of waiters) wake();
	}

	/** The earliest queued frame whose type is in `types`, waiting for one if needed. */
	async nextFrameOf(types: readonly number[]): Promise<Frame> {
		for (;;) {
			for (let index = 0; index < this.#queue.length; index++) {
				if (types.includes(this.#queue[index][0])) return this.#queue.splice(index, 1)[0];
			}
			const waiting = Promise.withResolvers<void>();
			this.#waiters.push(waiting.resolve);
			await waiting.promise;
		}
	}

	/**
	 * The next frame of `type`, waiting for one if it has not arrived yet. Frames of other
	 * types stay queued, so a scenario can read the frames it cares about in any order.
	 */
	async nextFrame(type: number): Promise<Frame> {
		for (;;) {
			for (let index = 0; index < this.#queue.length; index++) {
				if (this.#queue[index][0] === type) return this.#queue.splice(index, 1)[0];
			}
			const waiting = Promise.withResolvers<void>();
			this.#waiters.push(waiting.resolve);
			await waiting.promise;
		}
	}

	/** Sends a response HEADERS frame; `flags` defaults to a complete header block. */
	sendHeaders(streamId: number, payload: Buffer, flags: number = FLAG_END_HEADERS): void {
		this.socket.write(frame(FRAME_HEADERS, flags, streamId, payload));
	}

	/** Sends a CONTINUATION frame carrying the rest of a split header block. */
	sendContinuation(streamId: number, payload: Buffer): void {
		this.socket.write(frame(FRAME_CONTINUATION, FLAG_END_HEADERS, streamId, payload));
	}

	/** Sends a DATA frame, optionally padded the way RFC 9113 §6.1 allows. */
	sendData(streamId: number, payload: Buffer, flags = 0, padding = 0): void {
		if (padding === 0) {
			this.socket.write(frame(FRAME_DATA, flags, streamId, payload));
			return;
		}
		const padded = Buffer.concat([Buffer.from([padding]), payload, Buffer.alloc(padding)]);
		this.socket.write(frame(FRAME_DATA, flags | FLAG_PADDED, streamId, padded));
	}

	/** Sends a RST_STREAM frame. */
	sendRstStream(streamId: number, code: number): void {
		const payload = Buffer.alloc(4);
		payload.writeUInt32BE(code, 0);
		this.socket.write(frame(FRAME_RST_STREAM, 0, streamId, payload));
	}

	/** Sends a WINDOW_UPDATE frame for the connection (`streamId` 0) or a stream. */
	sendWindowUpdate(streamId: number, increment: number): void {
		const payload = Buffer.alloc(4);
		payload.writeUInt32BE(increment, 0);
		this.socket.write(frame(FRAME_WINDOW_UPDATE, 0, streamId, payload));
	}

	/** Sends a PING frame, either a request or its acknowledgement. */
	sendPing(payload: Buffer, ack: boolean): void {
		this.socket.write(frame(FRAME_PING, ack ? FLAG_ACK : 0, 0, payload));
	}

	/** Sends a GOAWAY frame. */
	sendGoaway(code: number, lastStreamId: number, opaque: Buffer): void {
		const payload = Buffer.alloc(8 + opaque.length);
		payload.writeUInt32BE(lastStreamId, 0);
		payload.writeUInt32BE(code, 4);
		opaque.copy(payload, 8);
		this.socket.write(frame(FRAME_GOAWAY, 0, 0, payload));
	}

	/** Waits until the client has processed everything sent before this call: PING and ACK. */
	async barrier(): Promise<void> {
		const payload = Buffer.from("barrier!");
		this.sendPing(payload, false);
		for (;;) {
			const received = await this.nextFrame(FRAME_PING);
			if ((received[1] & FLAG_ACK) !== 0 && received[3].equals(payload)) return;
		}
	}
}

/** The raw peer: accepts connections and hands each scenario its own connection. */
class RawServer {
	readonly server: net.Server;
	#waiters: ((connection: RawConnection) => void)[] = [];
	#pending: RawConnection[] = [];

	constructor() {
		this.server = net.createServer((socket) => {
			socket.setNoDelay(true);
			const connection = new RawConnection(socket, this.#settings);
			const waiter = this.#waiters.shift();
			if (waiter) waiter(connection);
			else this.#pending.push(connection);
		});
	}

	#settings: Buffer = Buffer.alloc(0);

	/** Starts listening on a loopback port and returns the base URL to connect to. */
	async listen(settingsPayload: Buffer): Promise<string> {
		this.#settings = settingsPayload;
		const listening = Promise.withResolvers<void>();
		this.server.listen(0, "127.0.0.1", () => listening.resolve());
		await listening.promise;
		const address = this.server.address() as net.AddressInfo;
		return `http://127.0.0.1:${address.port}`;
	}

	/** The next accepted connection, waiting for it if it has not arrived yet. */
	async accept(): Promise<RawConnection> {
		const pending = this.#pending.shift();
		if (pending) return pending;
		const accepted = Promise.withResolvers<RawConnection>();
		this.#waiters.push(accepted.resolve);
		return accepted.promise;
	}

	/** Stops listening. */
	async close(): Promise<void> {
		const closed = Promise.withResolvers<void>();
		this.server.close(() => closed.resolve());
		await closed.promise;
	}
}

/** The response header names every scenario reports. */
const SHOWN_HEADERS = [":status", "content-type", "cache-control", "x-dyn", "x-trl"];

/** The subset of `headers` the test compares, as JSON (so 200 and "200" differ). */
function show(headers: Record<string, unknown>): string {
	const shown: Record<string, unknown> = {};
	for (const name of SHOWN_HEADERS) {
		if (headers[name] !== undefined) shown[name] = headers[name];
	}
	return JSON.stringify(shown);
}

/**
 * Consumes a response stream without keeping its bytes. A stream whose readable side is
 * never read does not end, so the session would hold it open forever.
 */
function drain(request: http2.ClientHttp2Stream): void {
	request.on("data", () => {});
}

/** Connects a session and resolves once it is ready. */
async function connect(url: string): Promise<http2.ClientHttp2Session> {
	const session = http2.connect(url);
	const connected = Promise.withResolvers<void>();
	session.once("connect", () => connected.resolve());
	session.once("error", (error: NodeJS.ErrnoException) => {
		console.log(`unexpected session error ${error.code} ${error.message}`);
		connected.resolve();
	});
	await connected.promise;
	return session;
}

/**
 * Connects the client to `url` and returns it together with the raw peer it reached. The
 * accept promise is armed before connecting so a fast connection is never missed.
 */
async function connectAndAccept(server: RawServer, url: string): Promise<[http2.ClientHttp2Session, RawConnection]> {
	const accepted = server.accept();
	const session = await connect(url);
	return [session, await accepted];
}

/** Runs one scenario against a fresh connection and closes both sides afterwards. */
async function scenario(name: string, settingsPayload: Buffer, body: (server: RawServer, url: string) => Promise<void>): Promise<void> {
	console.log(`-- ${name}`);
	const server = new RawServer();
	const url = await server.listen(settingsPayload);
	await body(server, url);
	await server.close();
}

// A GET ends its request with the HEADERS frame; the response carries the body.
await scenario("get", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	console.log(`get session ${session.alpnProtocol} ${session.encrypted} ${session.connecting} ${session.closed}`);
	const request = session.request({ ":method": "GET", ":path": "/get" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`get response ${show(headers)}`));
	request.on("data", (chunk: Buffer) => console.log(`get data ${chunk.toString()}`));
	request.on("end", () => console.log("get end"));
	request.on("close", () => console.log("get close"));
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	console.log(`get request ${headers[1] & FLAG_END_STREAM ? "end-stream" : "open"} ${request.id} ${request.pending}`);
	connection.sendHeaders(headers[2], Buffer.concat([Buffer.from([0x88]), literalNew("content-type", "text/plain")]));
	await connection.barrier();
	connection.sendData(headers[2], Buffer.from("hello"), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// A body written before the session connects must not overtake its own HEADERS frame: the
// peer answers a DATA frame on an idle stream with GOAWAY PROTOCOL_ERROR.
await scenario("earlybody", Buffer.alloc(0), async (server, url) => {
	const accepted = server.accept();
	const session = http2.connect(url);
	session.on("error", (error: NodeJS.ErrnoException) => console.log(`earlybody session error ${error.code}`));
	const request = session.request({ ":method": "POST", ":path": "/earlybody" });
	console.log(`earlybody pending ${request.pending}`);
	request.write("early");
	request.end();
	request.on("response", (headers: Record<string, unknown>) => console.log(`earlybody response ${show(headers)}`));
	drain(request);
	const connection = await accepted;
	const first = await connection.nextFrameOf([FRAME_HEADERS, FRAME_DATA]);
	console.log(`earlybody first ${first[0] === FRAME_HEADERS ? "headers" : "data"}`);
	const second = await connection.nextFrameOf([FRAME_HEADERS, FRAME_DATA]);
	console.log(`earlybody second ${second[0] === FRAME_DATA ? "data" : "headers"} ${second[3].toString()}`);
	connection.sendHeaders(first[2], Buffer.from([0x88]));
	connection.sendData(first[2], Buffer.alloc(0), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// A POST body larger than the 65535-byte default window: the server must window it open.
await scenario("post", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "POST", ":path": "/post", "content-type": "application/octet-stream" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`post response ${show(headers)}`));
	request.on("data", (chunk: Buffer) => console.log(`post data ${chunk.toString()}`));
	let backpressure = false;
	const body = Buffer.alloc(200000, 0x61);
	for (let at = 0; at < body.length; at += 8192) {
		if (!request.write(body.subarray(at, at + 8192))) backpressure = true;
	}
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	let received = 0;
	for (;;) {
		const data = await connection.nextFrame(FRAME_DATA);
		received += data[3].length;
		// A window update with a zero increment is a protocol error, so skip empty frames.
		if (data[3].length > 0) {
			connection.sendWindowUpdate(0, data[3].length);
			connection.sendWindowUpdate(data[2], data[3].length);
		}
		if ((data[1] & FLAG_END_STREAM) !== 0) break;
	}
	console.log(`post body ${received} ${backpressure}`);
	connection.sendHeaders(headers[2], Buffer.concat([Buffer.from([0x88]), literalNew("content-type", "text/plain")]));
	await connection.barrier();
	connection.sendData(headers[2], Buffer.from("ok"), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// A response header block from a fixed byte vector: RFC 7541 Appendix C.4.1's Huffman
// encoding of `:status: 302` and `cache-control: private`.
await scenario("huffman", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/huffman" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`huffman response ${show(headers)}`));
	request.on("data", (chunk: Buffer) => console.log(`huffman data ${chunk.toString()}`));
	request.on("end", () => console.log("huffman end"));
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	const block = Buffer.from("488264025885aec3771a4b", "hex");
	connection.sendHeaders(headers[2], block);
	await connection.barrier();
	connection.sendData(headers[2], Buffer.from("moved"), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// Trailers that index the dynamic table entry the response added.
await scenario("dynamic", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/dynamic" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`dynamic response ${show(headers)}`));
	request.on("trailers", (headers: Record<string, unknown>) => console.log(`dynamic trailers ${show(headers)}`));
	request.on("end", () => console.log("dynamic end"));
	drain(request);
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	connection.sendHeaders(headers[2], Buffer.concat([Buffer.from([0x88]), indexedNew("x-dyn", "one")]));
	connection.sendData(headers[2], Buffer.from("body"));
	connection.sendHeaders(headers[2], Buffer.from("be0005782d74726c03796573", "hex"), FLAG_END_STREAM | FLAG_END_HEADERS);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// Request trailers: the stream asks for them once its body is written.
await scenario("clienttrailers", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "POST", ":path": "/clienttrailers" }, { waitForTrailers: true });
	request.on("wantTrailers", () => {
		console.log(`clienttrailers want ${request.writableEnded}`);
		request.sendTrailers({ "x-req-trailer": "yes" });
		console.log(`clienttrailers sent ${JSON.stringify(request.sentTrailers)}`);
	});
	request.on("response", (headers: Record<string, unknown>) => console.log(`clienttrailers response ${show(headers)}`));
	drain(request);
	request.write("payload");
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	const body = await connection.nextFrame(FRAME_DATA);
	console.log(`clienttrailers body ${body[3].toString()}`);
	const trailers = await connection.nextFrame(FRAME_HEADERS);
	console.log(`clienttrailers trailers ${trailers[1] & FLAG_END_STREAM ? "end-stream" : "open"}`);
	connection.sendHeaders(headers[2], Buffer.from([0x88]));
	connection.sendData(headers[2], Buffer.alloc(0), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// The peer resets the stream after the response headers.
await scenario("rst", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/rst" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`rst response ${show(headers)}`));
	request.on("aborted", () => console.log("rst aborted"));
	request.on("error", (error: NodeJS.ErrnoException) => console.log(`rst error ${error.code} ${error.message}`));
	request.on("close", () => console.log(`rst close ${request.rstCode}`));
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	connection.sendHeaders(headers[2], Buffer.concat([Buffer.from([0x88]), literalNew("content-type", "text/plain")]));
	await connection.barrier();
	connection.sendRstStream(headers[2], http2.constants.NGHTTP2_INTERNAL_ERROR);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// The client resets the stream itself.
await scenario("clientrst", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/clientrst" });
	request.on("aborted", () => console.log("clientrst aborted"));
	request.on("close", () => console.log(`clientrst close ${request.closed} ${request.rstCode}`));
	request.end();
	await connection.nextFrame(FRAME_HEADERS);
	request.close(http2.constants.NGHTTP2_CANCEL);
	const reset = await connection.nextFrame(FRAME_RST_STREAM);
	console.log(`clientrst code ${reset[3].readUInt32BE(0)}`);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// PING in both directions: ours gets an ACK, the peer's gets one from the client.
await scenario("ping", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/ping" });
	drain(request);
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	const pong = Promise.withResolvers<string>();
	session.ping(Buffer.from("12345678"), (error: Error | null, duration: number, payload: Buffer) => {
		pong.resolve(`${error === null} ${payload.toString()} ${duration >= 0}`);
	});
	const ping = await connection.nextFrame(FRAME_PING);
	console.log(`ping client ${ping[3].toString()}`);
	connection.sendPing(ping[3], true);
	console.log(`ping callback ${await pong.promise}`);
	const serverPing = Buffer.from("abcdefgh");
	session.once("ping", (payload: Buffer) => console.log(`ping event ${payload.toString()}`));
	connection.sendPing(serverPing, false);
	const ack = await connection.nextFrame(FRAME_PING);
	console.log(`ping ack ${(ack[1] & FLAG_ACK) !== 0} ${ack[3].toString()}`);
	connection.sendHeaders(headers[2], Buffer.from([0x88]));
	connection.sendData(headers[2], Buffer.alloc(0), FLAG_END_STREAM);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

// The peer's SETTINGS become the session's remoteSettings.
await scenario(
	"settings",
	settings([SETTINGS_HEADER_TABLE_SIZE, 8192], [SETTINGS_INITIAL_WINDOW_SIZE, 100000], [SETTINGS_MAX_FRAME_SIZE, 20000]),
	async (server, url) => {
		const [session, connection] = await connectAndAccept(server, url);
		const announced = Promise.withResolvers<void>();
		session.once("remoteSettings", () => announced.resolve());
		const request = session.request({ ":method": "GET", ":path": "/settings" });
		drain(request);
		request.end();
		await announced.promise;
		const remote = session.remoteSettings;
		console.log(`settings remote ${remote.headerTableSize} ${remote.initialWindowSize} ${remote.maxFrameSize} ${remote.enablePush}`);
		const local = session.localSettings;
		console.log(`settings local ${local.headerTableSize} ${local.initialWindowSize} ${local.maxFrameSize}`);
		const headers = await connection.nextFrame(FRAME_HEADERS);
		connection.sendHeaders(headers[2], Buffer.from([0x88]));
		connection.sendData(headers[2], Buffer.alloc(0), FLAG_END_STREAM);
		await connection.barrier();
		const closing = Promise.withResolvers<void>();
		session.close(() => closing.resolve());
		await closing.promise;
	},
);

// A GOAWAY with no error shuts the session down: no new streams, then close.
await scenario("goaway", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/goaway" });
	request.on("response", (headers: Record<string, unknown>) => console.log(`goaway response ${show(headers)}`));
	request.on("end", () => console.log("goaway end"));
	drain(request);
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	connection.sendHeaders(headers[2], Buffer.from([0x88]));
	await connection.barrier();
	connection.sendData(headers[2], Buffer.from("bye"), FLAG_END_STREAM);
	session.on("goaway", (code: number, lastStreamId: number, opaque: Buffer) =>
		console.log(`goaway event ${code} ${lastStreamId} ${opaque.toString()}`),
	);
	const closed = Promise.withResolvers<void>();
	session.on("close", () => {
		console.log(`goaway closed ${session.closed} ${session.destroyed}`);
		closed.resolve();
	});
	await connection.barrier();
	connection.sendGoaway(http2.constants.NGHTTP2_NO_ERROR, headers[2], Buffer.from("bye"));
	await closed.promise;
	try {
		session.request({ ":method": "GET", ":path": "/after" });
		console.log("goaway request allowed");
	} catch (error) {
		console.log(`goaway request ${(error as NodeJS.ErrnoException).code}`);
	}
});

// session.close() sends a GOAWAY of its own and settles its callback.
await scenario("close", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	const request = session.request({ ":method": "GET", ":path": "/close" });
	request.on("close", () => console.log("close stream"));
	drain(request);
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	connection.sendHeaders(headers[2], Buffer.from([0x88]));
	connection.sendData(headers[2], Buffer.alloc(0), FLAG_END_STREAM);
	await connection.barrier();
	const settled = Promise.withResolvers<void>();
	session.close(() => {
		console.log(`close callback ${session.closed} ${session.destroyed}`);
		settled.resolve();
	});
	const goaway = await connection.nextFrame(FRAME_GOAWAY);
	console.log(`close goaway ${goaway[3].readUInt32BE(4)} ${goaway[3].readUInt32BE(0)}`);
	try {
		session.request({ ":method": "GET", ":path": "/closed" });
		console.log("close request allowed");
	} catch (error) {
		console.log(`close request ${(error as NodeJS.ErrnoException).code}`);
	}
	await settled.promise;
});

// CONTINUATION frames and padding in both directions.
await scenario("framing", Buffer.alloc(0), async (server, url) => {
	const [session, connection] = await connectAndAccept(server, url);
	// A header value that does not shrink below one frame, so the request splits.
	const request = session.request({ ":method": "POST", ":path": "/framing", "x-pad": "0".repeat(30000) });
	drain(request);
	request.on("response", (headers: Record<string, unknown>) => console.log(`framing response ${show(headers)}`));
	request.on("data", (chunk: Buffer) => console.log(`framing data ${chunk.toString()}`));
	request.write("body");
	request.end();
	const headers = await connection.nextFrame(FRAME_HEADERS);
	const continuation = await connection.nextFrame(FRAME_CONTINUATION);
	console.log(`framing split ${(headers[1] & FLAG_END_HEADERS) === 0} ${(continuation[1] & FLAG_END_HEADERS) !== 0}`);
	console.log(`framing body ${(await connection.nextFrame(FRAME_DATA))[3].toString()}`);
	// The response splits too, and its HEADERS frame is padded and carries a priority block.
	const block = Buffer.concat([Buffer.from([0x88]), literalNew("content-type", "text/plain")]);
	const padded = Buffer.concat([Buffer.from([2]), Buffer.alloc(5), block.subarray(0, 3), Buffer.alloc(2)]);
	connection.sendHeaders(headers[2], padded, FLAG_PADDED | FLAG_PRIORITY);
	connection.sendContinuation(headers[2], block.subarray(3));
	connection.sendData(headers[2], Buffer.from("padded"), FLAG_END_STREAM, 4);
	await connection.barrier();
	const closing = Promise.withResolvers<void>();
	session.close(() => closing.resolve());
	await closing.promise;
});

console.log("done");
