// Oracle: bun and x2 print identical stdout for this file.
// The WebSocket client against a minimal RFC 6455 server over node:net, in the same process.
import { createHash } from "node:crypto";
import * as net from "node:net";

/** A server frame (never masked). */
function serverFrame(opcode: number, payload: Uint8Array, fin = true): Buffer {
	const first = (fin ? 0x80 : 0) | opcode;
	let head: Buffer;
	if (payload.length < 126) head = Buffer.from([first, payload.length]);
	else if (payload.length < 0x10000) head = Buffer.from([first, 126, payload.length >> 8, payload.length & 0xff]);
	else {
		head = Buffer.alloc(10);
		head[0] = first;
		head[1] = 127;
		head.writeBigUInt64BE(BigInt(payload.length), 2);
	}
	return Buffer.concat([head, payload]);
}

/** Unmasked client frames parsed from `buffer`, and the bytes left over. */
function clientFrames(buffer: Buffer): { frames: { opcode: number; payload: Buffer }[]; rest: Buffer } {
	const frames: { opcode: number; payload: Buffer }[] = [];
	let at = 0;
	while (buffer.length - at >= 6) {
		let length = buffer[at + 1] & 0x7f;
		let head = 2;
		if (length === 126) {
			length = buffer.readUInt16BE(at + 2);
			head = 4;
		} else if (length === 127) {
			length = Number(buffer.readBigUInt64BE(at + 2));
			head = 10;
		}
		if (buffer.length - at < head + 4 + length) break;
		const mask = buffer.subarray(at + head, at + head + 4);
		const payload = Buffer.from(buffer.subarray(at + head + 4, at + head + 4 + length));
		for (let i = 0; i < payload.length; i++) payload[i] ^= mask[i & 3];
		frames.push({ opcode: buffer[at] & 0x0f, payload });
		at += head + 4 + length;
	}
	return { frames, rest: buffer.subarray(at) };
}

const server = net.createServer((socket) => {
	let buffer = Buffer.alloc(0);
	let upgraded = false;
	// Clients that fail or terminate reset the connection.
	socket.on("error", () => {});
	socket.on("data", (chunk) => {
		buffer = Buffer.concat([buffer, chunk]);
		if (!upgraded) {
			const end = buffer.indexOf("\r\n\r\n");
			if (end === -1) return;
			const head = buffer.subarray(0, end).toString("latin1");
			buffer = buffer.subarray(end + 4);
			const path = head.split(" ")[1];
			const key = /sec-websocket-key: (.*)/i.exec(head)?.[1] ?? "";
			const custom = /x-test: (.*)/i.exec(head)?.[1] ?? "-";
			if (path === "/forbidden") return void socket.end("HTTP/1.1 403 Forbidden\r\nContent-Length: 0\r\n\r\n");
			const accept = path === "/bad-accept" ? "nope" : createHash("sha1").update(`${key}258EAFA5-E914-47DA-95CA-C5AB0DC85B11`).digest("base64");
			const protocol = /sec-websocket-protocol: (.*)/i.exec(head)?.[1]?.split(", ").at(-1);
			const extra = protocol === undefined ? "" : `Sec-WebSocket-Protocol: ${protocol}\r\n`;
			upgraded = true;
			// The greeting rides in the same packet as the handshake response.
			socket.write(Buffer.concat([
				Buffer.from(`HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\nSec-WebSocket-Accept: ${accept}\r\n${extra}\r\n`),
				serverFrame(1, Buffer.from(`hello ${path} ${custom}`)),
			]));
		}
		const { frames, rest } = clientFrames(buffer);
		buffer = rest;
		for (const { opcode, payload } of frames) {
			if (opcode === 8) {
				socket.end(serverFrame(8, payload));
			} else if (opcode === 9) {
				socket.write(serverFrame(10, payload));
			} else if (opcode === 10) {
				socket.write(serverFrame(1, Buffer.from(`server got pong ${payload}`)));
			} else if (payload.toString() === "fragments") {
				socket.write(Buffer.concat([serverFrame(1, Buffer.from("frag"), false), serverFrame(9, Buffer.from("mid")), serverFrame(0, Buffer.from("mented"))]));
			} else if (payload.toString() === "server close") {
				socket.end(serverFrame(8, Buffer.concat([Buffer.from([0x0f, 0xa1]), Buffer.from("bye")])));
			} else if (payload.toString() === "big") {
				socket.write(serverFrame(2, Buffer.alloc(70000, 7)));
			} else {
				socket.write(serverFrame(opcode, opcode === 1 ? Buffer.from(`echo ${payload}`) : payload));
			}
		}
	});
});
await new Promise<void>((resolve) => server.listen(0, "127.0.0.1", resolve));
const address = server.address();
const port = typeof address === "object" && address !== null ? address.port : 0;
const base = `ws://127.0.0.1:${port}`;

/** Describes a message's data. */
function show(data: unknown): string {
	if (typeof data === "string") return JSON.stringify(data);
	if (data instanceof ArrayBuffer) return `ArrayBuffer(${data.byteLength})`;
	if (Buffer.isBuffer(data)) return `Buffer(${data.length})`;
	if (data instanceof Blob) return `Blob(${data.size})`;
	return String(data);
}

/** Opens `url`, runs `script` on open, logs events until close. */
function session(label: string, url: string, init: unknown, script: (ws: WebSocket) => void): Promise<void> {
	const { promise, resolve } = Promise.withResolvers<void>();
	const ws: WebSocket = Reflect.construct(WebSocket, init === undefined ? [url] : [url, init]);
	const log = (...args: unknown[]) => console.log(label, ...args);
	log("created", ws.readyState, ws.binaryType, ws.url.replace(String(port), "PORT"), JSON.stringify(ws.protocol));
	ws.onopen = (event) => {
		log("open", event.type, ws.readyState, JSON.stringify(ws.protocol), JSON.stringify(ws.extensions));
		script(ws);
	};
	ws.onmessage = (event) => log("message", show(event.data));
	ws.addEventListener("pong", (event) => log("pong", show(Reflect.get(event, "data"))));
	ws.onerror = (event) => log("error", event.constructor.name, Reflect.get(event, "message")?.replace(String(port), "PORT"), ws.readyState);
	ws.onclose = (event) => {
		log("close", event.code, JSON.stringify(event.reason), event.wasClean, ws.readyState);
		resolve();
	};
	return promise;
}

console.log(WebSocket.CONNECTING, WebSocket.OPEN, WebSocket.CLOSING, WebSocket.CLOSED, WebSocket.prototype.CLOSED);

await session("echo", `${base}/echo`, { headers: { "x-test": "custom" } }, (ws) => {
	ws.send("text");
	ws.send(new Uint8Array([1, 2, 3]));
	ws.send(new Uint8Array([4, 5]).buffer);
	ws.send("fragments");
	ws.ping("ping data");
	ws.send("big");
	setTimeout(() => ws.close(), 100);
});

await session("binary types", `${base}/types`, undefined, (ws) => {
	ws.binaryType = "arraybuffer";
	ws.send(new Uint8Array([9]));
	setTimeout(() => {
		ws.binaryType = "blob";
		ws.send(new Blob([new Uint8Array([7, 8])]));
		ws.binaryType = "nope" as BinaryType;
		console.log("binary types", "binaryType after invalid", ws.binaryType);
		setTimeout(() => ws.close(1000, "done"), 100);
	}, 50);
});

await session("protocols", `${base}/protocols`, ["one", "two"], (ws) => ws.close(4000));
await session("http scheme", `http://127.0.0.1:${port}/http`, undefined, (ws) => ws.close());
await session("server close", `${base}/server-close`, undefined, (ws) => ws.send("server close"));
await session("forbidden", `${base}/forbidden`, undefined, () => {});
await session("bad accept", `${base}/bad-accept`, undefined, () => {});
await session("terminate", `${base}/terminate`, undefined, (ws) => {
	Reflect.apply(Reflect.get(ws, "terminate"), ws, []);
});

const pending = new WebSocket(`${base}/pending`);
try {
	pending.send("too early");
} catch (error) {
	console.log("send while connecting", error instanceof DOMException, Reflect.get(Object(error), "name"));
}
for (const args of [[999], [1004], [3000, "x".repeat(124)]]) {
	try {
		pending.close(...(args as [number, string?]));
	} catch (error) {
		console.log("close", args[0], Reflect.get(Object(error), "name"));
	}
}
pending.onerror = (event) => console.log("pending error", event.constructor.name);
pending.onclose = (event) => console.log("pending close", event.code, event.wasClean);
pending.close();
await new Promise((resolve) => setTimeout(resolve, 100));

for (const [url, protocols] of [["ftp://x/", undefined], ["ws://x/#frag", undefined], [base, ["a", "a"]], [base, ["a b"]]] as const) {
	try {
		new WebSocket(url, protocols);
	} catch (error) {
		console.log("constructor throws", Reflect.get(Object(error), "name"));
	}
}
server.close();
