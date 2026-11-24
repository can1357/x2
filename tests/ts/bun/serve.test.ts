// Oracle: bun and x2 print identical stdout for this file.
const enc = new TextEncoder();
/** Resolved once the client read the first streamed chunk; the stream's second chunk waits for it. */
const firstSeen = Promise.withResolvers<void>();
/** The `/hang` request reached the handler. */
const arrived = Promise.withResolvers<void>();
/** The `/hang` request's signal aborted. */
const aborted = Promise.withResolvers<void>();
const server = Bun.serve({
	hostname: "127.0.0.1",
	port: 0,
	development: false,
	idleTimeout: 0,
	fetch(req, srv) {
		const { pathname } = new URL(req.url);
		if (pathname === "/throw") throw new Error("boom");
		if (pathname === "/undefined") return undefined as unknown as Response;
		if (pathname === "/ip") {
			const ip = srv.requestIP(req);
			return Response.json({ address: ip?.address, family: ip?.family, port: typeof ip?.port, url: req.url.replace(/:\d+/, ":PORT"), method: req.method });
		}
		if (pathname === "/echo") return req.text().then(text => new Response(`echo:${text.length}`, { headers: { "x-a": "1", "set-cookie": "a=1" } }));
		if (pathname === "/sse") {
			let n = 0;
			const body = new ReadableStream({
				async pull(controller) {
					if (n === 1) await firstSeen.promise;
					controller.enqueue(enc.encode(`data: ${n++}\n\n`));
					if (n === 3) controller.close();
				},
			});
			return new Response(body, { headers: { "content-type": "text/event-stream" } });
		}
		if (pathname === "/hang") {
			req.signal.addEventListener("abort", () => aborted.resolve());
			arrived.resolve();
			return Promise.withResolvers<Response>().promise;
		}
		if (pathname === "/big") return new Response(new Uint8Array(3 * 1024 * 1024).fill(97));
		return new Response("hello");
	},
});
console.log("server", typeof server.port, server.hostname, server.url.protocol, server.address.family, server.development, server.pendingRequests);
const base = `http://127.0.0.1:${server.port}`;

for (const path of ["/", "/throw", "/undefined", "/ip"]) {
	const res = await fetch(base + path);
	console.log(path, res.status, res.headers.get("content-type"), res.headers.get("content-length"), await res.text());
}
const echo = await fetch(`${base}/echo`, { method: "POST", body: "x".repeat(200_000) });
console.log("echo", echo.status, echo.headers.get("x-a"), echo.headers.getSetCookie(), await echo.text());
const head = await fetch(base, { method: "HEAD" });
console.log("head", head.status, head.headers.get("content-length"), (await head.text()).length);
const big = await fetch(`${base}/big`);
console.log("big", big.headers.get("content-length"), (await big.arrayBuffer()).byteLength);

// A streamed body reaches the client chunk by chunk: the second chunk waits for the first to arrive.
const sse = await fetch(`${base}/sse`);
const reader = sse.body!.getReader();
const first = new TextDecoder().decode((await reader.read()).value);
firstSeen.resolve();
let rest = "";
for (;;) {
	const { done, value } = await reader.read();
	if (done) break;
	rest += new TextDecoder().decode(value);
}
console.log("sse", sse.headers.get("content-type"), JSON.stringify(first), JSON.stringify(rest));

// A client that goes away aborts the request's signal.
const controller = new AbortController();
const hang = fetch(`${base}/hang`, { signal: controller.signal }).catch((error: Error) => error.name);
await arrived.promise;
console.log("pending", server.pendingRequests);
controller.abort();
console.log("hang", await hang);
await aborted.promise;
console.log("aborted");

const handled = Bun.serve({
	hostname: "localhost",
	port: 0,
	development: false,
	error: error => new Response(`handled ${(error as Error).message}`, { status: 503 }),
	fetch() {
		throw new Error("x");
	},
});
const res = await fetch(`http://localhost:${handled.port}/`);
console.log("error handler", handled.hostname, res.status, await res.text());
try {
	Bun.serve({ hostname: "127.0.0.1", port: server.port, fetch: () => new Response("") });
} catch (error) {
	const e = error as NodeJS.ErrnoException;
	console.log("in use", e.code, e.message.replace(String(server.port), "PORT"), e.syscall);
}
await server.stop(true);
await handled.stop();
console.log("stopped");
