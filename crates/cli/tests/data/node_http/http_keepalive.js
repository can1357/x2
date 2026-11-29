// RUN: %tiers %s
// STDOUT-FILE: http_keepalive.out
// ONLY: macos linux

// Keep-alive: an Agent reuses one connection for sequential requests, queues requests past
// maxSockets, and a non-keep-alive agent closes each connection.
const http = require("http");

const ports = new Set();
let connections = 0;
const server = http.createServer((req, res) => {
	ports.add(req.socket.remotePort);
	res.end(`${req.url}:${req.headers.connection}`);
});
server.on("connection", () => connections++);

function get(agent, path) {
	return new Promise((resolve, reject) => {
		const req = http.get({ host: "127.0.0.1", port: server.address().port, path, agent }, res => {
			let body = "";
			res.on("data", c => (body += c));
			res.on("end", () => resolve([body, req.reusedSocket, res.headers["keep-alive"]]));
		});
		req.on("error", reject);
	});
}

server.listen(0, "127.0.0.1", async () => {
	const agent = new http.Agent({ keepAlive: true, maxSockets: 1 });
	for (let i = 0; i < 3; i++) console.log("sequential", JSON.stringify(await get(agent, `/s${i}`)));
	console.log("one connection", ports.size, connections);
	const parallel = await Promise.all([1, 2, 3, 4].map(i => get(agent, `/p${i}`)));
	console.log("queued", JSON.stringify(parallel.map(r => r[0])), ports.size, connections);
	await new Promise(resolve => setImmediate(resolve));
	const name = Object.keys(agent.freeSockets)[0];
	console.log("free", name === `127.0.0.1:${server.address().port}:`, agent.freeSockets[name].length, Object.keys(agent.sockets).length);
	agent.destroy();

	const closing = new http.Agent({ keepAlive: false });
	const before = connections;
	for (let i = 0; i < 2; i++) console.log("closing", JSON.stringify(await get(closing, `/c${i}`)));
	console.log("new connections", connections - before);

	const parallelDefault = await Promise.all([1, 2, 3].map(i => get(undefined, `/g${i}`)));
	console.log("global agent", JSON.stringify(parallelDefault.map(r => r[0])), http.globalAgent.keepAlive);
	server.close(() => console.log("closed"));
});
