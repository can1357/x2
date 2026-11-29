// RUN: %tiers %s
// STDOUT-FILE: ports.out
// ONLY: macos linux

// Transfer to a worker while the main thread is blocked: the endpoint and its queue,
// not a JS relay in the source interpreter, must travel with the serialized message.
const { Worker, isMainThread, parentPort, MessageChannel, MessagePort, receiveMessageOnPort } = require("worker_threads");

if (isMainThread) main();
else parentPort.once("message", ({ port, alias, words, bytes }) => {
	port.postMessage([port === alias, port instanceof MessagePort, receiveMessageOnPort(port).message, new Uint8Array(bytes)[0]].join(":"));
	port.postMessage(receiveMessageOnPort(port).message);
	const nested = new MessageChannel();
	nested.port1.postMessage("nested");
	port.postMessage(nested.port2, [nested.port2]);
	nested.port1.close();
	port.close();
	Atomics.store(words, 0, 1);
	Atomics.notify(words, 0);
});

function rejects(callback) {
	try { callback(); return false; } catch { return true; }
}

async function main() {
	const { port1, port2 } = new MessageChannel();
	const worker = new Worker(__filename);
	const exited = new Promise((resolve) => worker.once("exit", resolve));
	const bytes = new ArrayBuffer(1);
	new Uint8Array(bytes)[0] = 42;
	console.log("rejected", rejects(() => worker.postMessage(port2)),
		rejects(() => worker.postMessage({}, [port2, port2])),
		rejects(() => port2.postMessage({}, [port2])),
		rejects(() => worker.postMessage({ get fails() { throw Error("getter"); } }, [bytes, port2])),
		bytes.byteLength);
	port2.postMessage("still owned");
	console.log("rollback", receiveMessageOnPort(port1).message);
	port1.postMessage("before 1");
	port1.postMessage("before 2");
	const words = new Int32Array(new SharedArrayBuffer(4));
	worker.postMessage({ port: port2, alias: port2, words, bytes }, [bytes, port2]);
	console.log("moved", bytes.byteLength, rejects(() => worker.postMessage(port2, [port2])), receiveMessageOnPort(port2) === undefined);
	// No event-loop turn is possible in the parent between transfer and the worker's reply.
	if (Atomics.wait(words, 0, 0, 30000) === "timed-out") throw Error("worker failed to receive transferred port");
	console.log("replies", receiveMessageOnPort(port1).message, receiveMessageOnPort(port1).message);
	const nested = receiveMessageOnPort(port1).message;
	console.log("nested", receiveMessageOnPort(nested).message, receiveMessageOnPort(port1) === undefined);
	nested.close();
	port1.close();
	console.log("exit", await exited);

	// Transfer from inside a delivery. The old reactor must stop, leaving the remaining
	// entries (including an actual undefined payload) available to the new wrapper.
	const input = new MessageChannel();
	const carrier = new MessageChannel();
	input.port1.postMessage("first");
	input.port1.postMessage(undefined);
	input.port1.postMessage("third");
	const first = await new Promise((resolve) => input.port2.once("message", (value) => {
		carrier.port1.postMessage(input.port2, [input.port2]);
		resolve(value);
	}));
	const adopted = receiveMessageOnPort(carrier.port2).message;
	console.log("handoff", first, receiveMessageOnPort(adopted).message === undefined,
		receiveMessageOnPort(adopted).message, receiveMessageOnPort(adopted) === undefined);
	console.log("refs", adopted.hasRef(), (adopted.ref(), adopted.hasRef()), (adopted.unref(), adopted.hasRef()));
	const closed = new Promise((resolve) => adopted.once("close", () => resolve("close")));
	adopted.ref();
	input.port1.close();
	console.log("peer", await closed, adopted.hasRef());
	carrier.port1.close();
	carrier.port2.close();
}
