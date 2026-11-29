// RUN: %tiers %s
// STDOUT-FILE: https_roundtrip.out
// ONLY: macos linux

const https = require("node:https");
const tls = require("node:tls");
const { ca, cert, key } = require("./tls-fixture.js");

const agent = new https.Agent({ keepAlive: true, maxSockets: 1 });
const server = https.createServer({ key, cert }, (req, res) => {
	let text = "";
	req.on("data", chunk => { text += chunk; });
	req.on("end", () => res.end(`${req.method} ${req.url} ${text}`));
});

function send(path, options, payload) {
	return new Promise((resolve, reject) => {
		const url = `https://127.0.0.1:${server.address().port}${path}`;
		const response = res => {
			const { encrypted, authorized } = res.socket;
			let text = "";
			res.on("data", chunk => { text += chunk; });
			res.on("end", () => resolve([encrypted, authorized, req.reusedSocket, text]));
		};
		const req = payload === undefined
			? https.get(new URL(url), options, response)
			: https.request(url, { ...options, method: "POST" }, response);
		req.on("error", reject);
		if (payload !== undefined) req.end(payload);
	});
}

server.listen(0, "127.0.0.1", async () => {
	try {
		const options = { agent, ca, servername: "localhost-ecc", checkServerIdentity: Object.freeze((name, peer) => tls.checkServerIdentity(name, peer)) };
		console.log("post", JSON.stringify(await send("/write?q=1", options, "hello")));
		await new Promise(resolve => setImmediate(resolve));
		console.log("get", JSON.stringify(await send("/read", options)));
		await new Promise(resolve => setImmediate(resolve));
		for (const [label, changes] of [["untrusted", { ca: undefined }], ["wrong host", { servername: "other.invalid" }]]) {
			try {
				await send("/denied", { ...options, ...changes });
				console.log(label, "accepted");
			} catch (err) {
				console.log(label, label === "wrong host" ? err.code : "rejected");
			}
		}
	} finally {
		agent.destroy();
		server.close();
	}
});
