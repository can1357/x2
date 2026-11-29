// RUN: %tiers %s
// STDOUT-FILE: upgrade_head.out
// ONLY: macos linux

// Upgrade and CONNECT heads: bytes after a 101 response (or a CONNECT tunnel's 200) that
// arrive in the same packet are handed to the `upgrade`/`connect` listener as its `head`,
// while bytes arriving later are delivered as socket `data`.
const http = require("http");
const net = require("net");

// A loopback server answering the first request bytes with `reply(socket)`, resolving with
// its port and a `close` that drops the connections it accepted.
async function server(reply) {
	const listening = Promise.withResolvers();
	const accepted = [];
	const srv = net.createServer(socket => {
		accepted.push(socket);
		socket.on("error", () => {});
		socket.once("data", () => socket.write(reply(socket)));
	});
	srv.listen(0, "127.0.0.1", () => listening.resolve(srv.address().port));
	const port = await listening.promise;
	return {
		port,
		close: async () => {
			for (const socket of accepted) socket.destroy();
			const closed = Promise.withResolvers();
			srv.close(closed.resolve);
			await closed.promise;
		},
	};
}

// The 101 head and one WebSocket frame in a single write: the frame is the `head`.
async function samePacket() {
	const head = Buffer.from("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n");
	const frame = Buffer.from([0x81, 5, 104, 101, 108, 108, 111]);
	const srv = await server(() => Buffer.concat([head, frame]));
	const done = Promise.withResolvers();
	const req = http.request({ host: "127.0.0.1", port: srv.port, headers: { Connection: "Upgrade", Upgrade: "websocket" } });
	req.on("error", () => {});
	req.on("upgrade", (res, socket, incoming) => {
		console.log("same packet", res.statusCode, incoming.length, JSON.stringify([...incoming]));
		socket.on("error", () => {});
		socket.destroy();
		done.resolve();
	});
	req.end();
	await done.promise;
	await srv.close();
}

// The 101 head alone, then the frame once the client asks for it: the frame is `data`.
async function laterData() {
	const head = Buffer.from("HTTP/1.1 101 Switching Protocols\r\nUpgrade: websocket\r\nConnection: Upgrade\r\n\r\n");
	const frame = Buffer.from([0x81, 5, 104, 101, 108, 108, 111]);
	const srv = await server(socket => {
		socket.on("data", () => socket.write(frame));
		return head;
	});
	const done = Promise.withResolvers();
	const req = http.request({ host: "127.0.0.1", port: srv.port, headers: { Connection: "Upgrade", Upgrade: "websocket" } });
	req.on("error", () => {});
	req.on("upgrade", (res, socket, incoming) => {
		console.log("later head", res.statusCode, incoming.length, JSON.stringify([...incoming]));
		socket.on("error", () => {});
		socket.on("data", data => {
			console.log("later data", data.length, JSON.stringify([...data]));
			socket.destroy();
			done.resolve();
		});
		socket.write("go");
	});
	req.end();
	await done.promise;
	await srv.close();
}

// A CONNECT tunnel whose 200 response and trailing payload share one write.
async function connect() {
	const head = Buffer.from("HTTP/1.1 200 Connection Established\r\n\r\n");
	const payload = Buffer.from([1, 2, 3, 4, 5]);
	const srv = await server(() => Buffer.concat([head, payload]));
	const done = Promise.withResolvers();
	const req = http.request({ host: "127.0.0.1", port: srv.port, method: "CONNECT", path: "example.com:443" });
	req.on("error", () => {});
	req.on("connect", (res, socket, incoming) => {
		console.log("connect", res.statusCode, incoming.length, JSON.stringify([...incoming]));
		socket.on("error", () => {});
		socket.destroy();
		done.resolve();
	});
	req.end();
	await done.promise;
	await srv.close();
}

(async () => {
	await samePacket();
	await laterData();
	await connect();
})();
