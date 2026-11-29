// RUN: %tiers %s
// STDOUT-FILE: http_chunked.out
// ONLY: macos linux

// Chunked bodies both ways (many writes, trailers, empty chunks), large bodies through
// backpressure ('drain', pipe), and Content-Length bodies split across reads.
const http = require("http");
const net = require("net");
const crypto = require("crypto");

const big = Buffer.alloc(3 * 1024 * 1024);
for (let i = 0; i < big.length; i++) big[i] = (i * 31 + 7) & 0xff;
const bigHash = crypto.createHash("sha256").update(big).digest("hex");

const server = http.createServer((req, res) => {
	const chunks = [];
	req.on("data", c => chunks.push(c));
	req.on("end", () => {
		const body = Buffer.concat(chunks);
		if (req.url === "/echo-trailers") {
			res.writeHead(200, { Trailer: "X-Sum" });
			res.write("a");
			res.write("");
			res.write("bc");
			res.addTrailers({ "X-Sum": String(body.length), "X-Got": JSON.stringify(req.trailers) });
			res.end();
		} else if (req.url === "/big") {
			// Write the big body in pieces honoring backpressure.
			let offset = 0;
			let drains = 0;
			const step = 256 * 1024;
			const pump = () => {
				while (offset < big.length) {
					const piece = big.subarray(offset, offset + step);
					offset += step;
					if (!res.write(piece)) {
						drains++;
						res.once("drain", pump);
						return;
					}
				}
				res.end(() => console.log("server drains seen", drains > 0));
			};
			pump();
		} else if (req.url === "/upload") {
			res.end(`${body.length} ${crypto.createHash("sha256").update(body).digest("hex") === bigHash}`);
		} else {
			res.end(`${req.headers["transfer-encoding"]} ${body.toString()}`);
		}
	});
});

function call(options, write) {
	return new Promise((resolve, reject) => {
		const req = http.request({ host: "127.0.0.1", port: server.address().port, ...options }, res => {
			const chunks = [];
			res.on("data", c => chunks.push(c));
			res.on("end", () => resolve({ res, body: Buffer.concat(chunks) }));
		});
		req.on("error", reject);
		write(req);
	});
}

function raw(text) {
	return new Promise(resolve => {
		const socket = net.connect(server.address().port, "127.0.0.1", () => {
			// Send byte by byte across ticks to split every token.
			let i = 0;
			const next = () => {
				if (i < text.length) {
					socket.write(text[i++]);
					setImmediate(next);
				}
			};
			next();
		});
		let out = "";
		socket.on("data", d => (out += d));
		socket.on("end", () => resolve(out.replace(/Date: [^\r]*\r\n/g, "")));
	});
}

server.listen(0, "127.0.0.1", async () => {
	let r = await call({ method: "POST", path: "/plain" }, req => {
		for (const part of ["al", "pha", "", "-", "beta"]) req.write(part);
		req.end();
	});
	console.log("chunked request", r.body.toString());

	r = await call({ method: "POST", path: "/echo-trailers", headers: { Trailer: "X-Req" } }, req => {
		req.write("12345");
		req.addTrailers({ "X-Req": "yes" });
		req.end();
	});
	console.log("trailers", r.res.headers["transfer-encoding"], r.body.toString(), JSON.stringify(r.res.trailers), JSON.stringify(r.res.rawTrailers));

	r = await call({ path: "/big" }, req => req.end());
	console.log("big download", r.body.length, crypto.createHash("sha256").update(r.body).digest("hex") === bigHash);

	r = await call({ method: "POST", path: "/upload" }, req => {
		let offset = 0;
		const pump = () => {
			while (offset < big.length) {
				const piece = big.subarray(offset, offset + 100000);
				offset += 100000;
				if (!req.write(piece)) return req.once("drain", pump);
			}
			req.end();
		};
		pump();
	});
	console.log("big upload", r.body.toString());

	r = await call({ method: "POST", path: "/upload", headers: { "Content-Length": big.length } }, req => req.end(big));
	console.log("content-length upload", r.body.toString());

	console.log(JSON.stringify(await raw("POST /split HTTP/1.1\r\nHost: x\r\nTransfer-Encoding: chunked\r\nConnection: close\r\n\r\n3;ext=1\r\nabc\r\n2\r\nde\r\n0\r\nX-T: 1\r\n\r\n")));
	console.log(JSON.stringify(await raw("POST /split HTTP/1.1\r\nHost: x\r\nContent-Length: 4\r\nConnection: close\r\n\r\nwxyz")));
	server.close(() => console.log("closed"));
});
