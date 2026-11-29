// RUN: %tiers %s
// STDOUT-FILE: http_roundtrip.out
// ONLY: macos linux

// Server and client round trips: methods, status lines, header handling, both body framings.
const http = require("http");

function show(label, res, body) {
	const headers = { ...res.headers };
	delete headers.date;
	console.log(label, res.statusCode, JSON.stringify(res.statusMessage), res.httpVersion, JSON.stringify(headers), JSON.stringify(body));
}

const server = http.createServer((req, res) => {
	let body = "";
	req.setEncoding("utf8");
	req.on("data", chunk => (body += chunk));
	req.on("end", () => {
		const seen = { ...req.headers };
		delete seen.host;
		console.log("server", req.method, req.url, req.httpVersion, JSON.stringify(seen), JSON.stringify(body), req.complete);
		switch (req.url) {
			case "/length":
				res.end(`got ${body.length}`);
				break;
			case "/chunked":
				res.setHeader("X-Mode", "chunked");
				res.write("one,");
				res.write(Buffer.from("two,"));
				res.end("three");
				break;
			case "/head":
				res.writeHead(201, "Made", { "Content-Type": "text/plain", "X-List": ["a", "b"] });
				res.end("ignored for HEAD");
				break;
			case "/empty":
				res.statusCode = 204;
				res.end();
				break;
			case "/unicode":
				res.writeHead(200, { "Content-Type": "text/plain; charset=utf-8" });
				res.end("héllo wörld ✓");
				break;
			default:
				res.statusCode = 404;
				res.end("missing");
		}
	});
});

function request(options, body, mode) {
	return new Promise((resolve, reject) => {
		const req = http.request({ host: "127.0.0.1", port: server.address().port, ...options }, res => {
			const chunks = [];
			res.on("data", c => chunks.push(c));
			res.on("end", () => {
				show(`${options.method || "GET"} ${options.path}`, res, Buffer.concat(chunks).toString());
				resolve();
			});
		});
		req.on("error", reject);
		if (mode === "write") {
			req.write(body.slice(0, 3));
			req.write(body.slice(3));
			req.end();
		} else {
			req.end(body);
		}
	});
}

server.listen(0, "127.0.0.1", async () => {
	console.log("listening", server.listening, typeof server.address().port, server.address().family);
	await request({ method: "POST", path: "/length", headers: { "X-Test": "1" } }, "abcdef", "end");
	await request({ method: "POST", path: "/length" }, "chunked body", "write");
	await request({ method: "PUT", path: "/chunked", headers: { "content-type": "text/plain" } }, "", "end");
	await request({ method: "HEAD", path: "/head" });
	await request({ path: "/empty" });
	await request({ path: "/unicode" });
	await request({ path: "/nowhere?x=1&y=2" });
	await new Promise(resolve => {
		let reads = 0;
		const options = Object.freeze({ get path() { reads++; return "/length"; } });
		http.get(`http://127.0.0.1:${server.address().port}/overridden`, options, res => {
			if (reads !== 1 || "port" in options || "host" in options) throw Error("request options leaked");
			res.resume();
			res.on("end", () => {
				console.log("get", res.statusCode, res.complete, typeof res.rawHeaders.length);
				resolve();
			});
		});
	});
	server.close(() => console.log("closed"));
});
