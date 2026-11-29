// RUN: %tiers %s
// STDOUT-FILE: http_errors.out
// ONLY: macos linux

// Error paths: refused connections, unknown hosts, ports in use, malformed requests and
// responses, oversized heads, hang-ups, header validation and writes after end.
const http = require("http");
const net = require("net");

function describe(err) {
	return `${err.code} ${err.message}`.replace(/:\d{4,5}\b/g, ":PORT").replace(/\d{4,5}$/, "PORT");
}

function step(label, run) {
	return new Promise(resolve => {
		run(text => {
			console.log(label, text);
			resolve();
		});
	});
}

function raw(port, text) {
	return new Promise(resolve => {
		const socket = net.connect(port, "127.0.0.1", () => socket.write(text));
		let out = "";
		socket.on("data", d => (out += d));
		socket.on("close", () => resolve(out.replace(/Date: [^\r]*\r\n/g, "")));
		socket.on("error", () => {});
	});
}

const server = http.createServer((req, res) => {
	if (req.url === "/hangup") {
		req.socket.destroy();
		return;
	}
	if (req.url === "/abort-body") {
		res.writeHead(200, { "Content-Length": "100" });
		res.write("partial");
		setImmediate(() => req.socket.destroy());
		return;
	}
	res.end("ok");
	res.on("finish", () => {
		try {
			res.setHeader("X-Late", "1");
		} catch (e) {
			console.log("late header", e.code);
		}
	});
});
server.on("clientError", (err, socket) => {
	console.log("clientError", err.code);
	socket.end("HTTP/1.1 400 Bad Request\r\n\r\n");
});

server.listen(0, "127.0.0.1", async () => {
	const port = server.address().port;
	await step("refused", done => {
		const probe = net.createServer().listen(0, "127.0.0.1", () => {
			const closedPort = probe.address().port;
			probe.close(() => {
				http.get(`http://127.0.0.1:${closedPort}/`).on("error", e => done(`${describe(e)} ${e.syscall} ${e.address}`));
			});
		});
	});
	await step("unknown host", done => {
		http.get("http://nonexistent.invalid/").on("error", e => done(`${e.code} ${e.syscall} ${e.hostname}`));
	});
	await step("in use", done => {
		const other = net.createServer();
		other.on("error", e => done(`${describe(e)} ${e.syscall}`));
		other.listen(port, "127.0.0.1");
	});
	await step("hang up", done => {
		http.get(`http://127.0.0.1:${port}/hangup`).on("error", e => done(describe(e)));
	});
	await step("aborted body", done => {
		http.get(`http://127.0.0.1:${port}/abort-body`, res => {
			res.on("data", () => {});
			res.on("aborted", () => console.log("res aborted"));
			res.on("error", e => done(`${describe(e)} complete=${res.complete}`));
		});
	});
	console.log("bad method", JSON.stringify(await raw(port, "BREW / HTTP/1.1\r\nHost: x\r\n\r\n")));
	console.log("bad header", JSON.stringify(await raw(port, "GET / HTTP/1.1\r\nBad Header: x\r\n\r\n")));
	console.log("bad length", JSON.stringify(await raw(port, "POST / HTTP/1.1\r\nHost: x\r\nContent-Length: 1x\r\n\r\n")));
	server.removeAllListeners("clientError");
	console.log("overflow", JSON.stringify(await raw(port, `GET / HTTP/1.1\r\nHost: x\r\nX-Big: ${"a".repeat(20000)}\r\n\r\n`)));
	console.log("no host", JSON.stringify(await raw(port, "GET / HTTP/1.1\r\n\r\n")));
	console.log("http/1.0", JSON.stringify(await raw(port, "GET / HTTP/1.0\r\n\r\n")));

	const bad = net.createServer(s => s.end("HTTP/1.1 abc OK\r\n\r\n"));
	await new Promise(r => bad.listen(0, "127.0.0.1", r));
	await step("bad response", done => {
		http.get(`http://127.0.0.1:${bad.address().port}/`).on("error", e => done(`${e.code} ${e.message}`));
	});
	bad.close();

	for (const [name, value] of [["Bad Name", "x"], ["X-Ok", "bad\nvalue"], ["X-Undef", undefined]]) {
		try {
			new http.OutgoingMessage().setHeader(name, value);
		} catch (e) {
			console.log("header", e.code, e.message);
		}
	}
	await step("write after end", done => {
		const req = http.request({ host: "127.0.0.1", port, method: "POST" }, res => res.resume());
		req.end("x");
		req.on("error", e => done(e.code));
		req.write("more", err => console.log("write callback", err.code));
	});
	await step("destroyed request", done => {
		const req = http.get(`http://127.0.0.1:${port}/`);
		req.on("error", e => done(`${e.code} ${e.message}`));
		req.on("close", () => console.log("request close", req.destroyed));
		req.destroy();
	});
	server.close(() => console.log("closed"));
});
