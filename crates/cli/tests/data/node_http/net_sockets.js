// RUN: %tiers %s
// STDOUT-FILE: net_sockets.out
// ONLY: macos linux

// node:net: echo round trips, half-open sockets, addresses, Unix sockets, ref/unref, events.
const net = require("net");
const os = require("os");
const path = require("path");

console.log("isIP", net.isIP("127.0.0.1"), net.isIP("::1"), net.isIP("fe80::1%lo0"), net.isIP("1.2.3"), net.isIP("::ffff:1.2.3.4"), net.isIPv4("256.0.0.1"), net.isIPv6("1::2::3"));

function echoServer(options) {
	return net.createServer(options, socket => {
		socket.on("data", d => socket.write(d));
		socket.on("end", () => {
			console.log("server end", socket.allowHalfOpen);
			socket.end("bye");
		});
	});
}

async function tcp() {
	const server = echoServer({ allowHalfOpen: true });
	await new Promise(r => server.listen(0, "127.0.0.1", r));
	const { port, family, address } = server.address();
	console.log("server address", family, address, port > 0);
	await new Promise(resolve => {
		const events = [];
		const socket = net.connect({ port, host: "127.0.0.1" });
		console.log("connecting", socket.connecting, socket.readyState, socket.pending);
		socket.setNoDelay(true);
		socket.setKeepAlive(true, 1000);
		socket.on("lookup", () => events.push("lookup"));
		socket.on("connect", () => {
			events.push("connect");
			console.log("connected", socket.readyState, socket.remoteAddress, socket.remotePort === port, socket.remoteFamily, socket.localAddress, socket.address().family);
			let returned = false;
			let sequence = 0;
			socket.write("hello ", err => {
				if (err || !returned || sequence++ !== 0) throw Error("early or out-of-order write callback");
			});
			socket.write(Buffer.from("world"), err => {
				if (err || !returned || sequence++ !== 1) throw Error("early or out-of-order write callback");
			});
			returned = true;
			socket.end();
		});
		socket.on("ready", () => events.push("ready"));
		let got = "";
		socket.setEncoding("utf8");
		socket.on("data", d => (got += d));
		socket.on("end", () => events.push("end"));
		socket.on("finish", () => events.push("finish"));
		socket.on("close", hadError => {
			console.log("client", JSON.stringify(got), events.join(","), hadError, socket.bytesRead, socket.bytesWritten, socket.destroyed, socket.readyState);
			resolve();
		});
	});
	await new Promise(r => server.close(r));
	console.log("server closed", server.listening, server.address());
}

async function unix() {
	const file = path.join(os.tmpdir(), `x2-net-${process.pid}.sock`);
	const server = echoServer();
	await new Promise(r => server.listen(file, r));
	console.log("unix address", server.address() === file);
	await new Promise(resolve => {
		const socket = net.connect(file, () => socket.end("over unix"));
		let got = "";
		socket.on("data", d => (got += d));
		socket.on("close", () => {
			console.log("unix", JSON.stringify(got));
			resolve();
		});
	});
	await new Promise(r => server.close(r));
}

async function backpressure() {
	const server = net.createServer(socket => {
		socket.pause();
		setTimeout(() => socket.resume(), 50);
		let total = 0;
		socket.on("data", d => (total += d.length));
		socket.on("end", () => socket.end(String(total)));
	});
	await new Promise(r => server.listen(0, "127.0.0.1", r));
	await new Promise(resolve => {
		const socket = net.connect(server.address().port, "127.0.0.1");
		const chunk = Buffer.alloc(64 * 1024, 1);
		let writes = 0;
		let sawFalse = false;
		const pump = () => {
			while (writes < 64) {
				writes++;
				if (!socket.write(chunk)) {
					sawFalse = true;
					socket.once("drain", pump);
					return;
				}
			}
			socket.end();
		};
		socket.on("connect", pump);
		let reply = "";
		socket.on("data", d => (reply += d));
		socket.on("close", () => {
			console.log("backpressure", reply, sawFalse);
			resolve();
		});
	});
	server.close();
}

async function errors() {
	await new Promise(resolve => {
		const socket = net.connect({ port: 1, host: "127.0.0.1" });
		socket.on("error", e => console.log("connect error", e.code, e.syscall, e.address, e.port));
		socket.on("close", hadError => {
			console.log("close after error", hadError);
			resolve();
		});
	});
	try {
		net.connect({ port: 70000 });
	} catch (e) {
		console.log("bad port", e.code, e.message);
	}
	const server = net.createServer();
	server.listen(0, "127.0.0.1");
	server.unref();
	console.log("unref keeps nothing alive", server.listening === false);
}

(async () => {
	await tcp();
	await unix();
	await backpressure();
	await errors();
})();
