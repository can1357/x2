// RUN: %tiers %s
// STDOUT-FILE: shared_atomics.out
// ONLY: macos linux

// SharedArrayBuffer memory shared with workers: Atomics read-modify-write from several
// workers at once, Atomics.wait in the parent woken by a worker's Atomics.notify, a worker
// waiting on the parent, and structuredClone sharing a SharedArrayBuffer's bytes.
const { Worker, isMainThread, parentPort, workerData } = require("worker_threads");

const WORKERS = 4;
const ROUNDS = 5000;

if (isMainThread) {
	main();
} else if (workerData.mode === "add") {
	const counters = new Int32Array(workerData.sab);
	for (let i = 0; i < ROUNDS; i++) {
		Atomics.add(counters, 0, 1);
		Atomics.sub(counters, 1, 2);
		counters[2 + workerData.index] += 1;
	}
	parentPort.postMessage("added");
} else if (workerData.mode === "ping") {
	const cells = new Int32Array(workerData.sab);
	// Wait until the parent stored 1, then answer by storing 2 and notifying it.
	const waited = Atomics.wait(cells, 0, 0, 10000);
	Atomics.store(cells, 1, waited === "ok" || waited === "not-equal" ? 2 : -1);
	Atomics.notify(cells, 1);
	const floats = new Float64Array(workerData.sab, 8, 2);
	floats[1] = floats[0] * 2;
}

function finished(worker) {
	return new Promise((resolve) => worker.on("exit", resolve));
}

async function main() {
	const sab = new SharedArrayBuffer(4 * (2 + WORKERS));
	const exits = [];
	for (let index = 0; index < WORKERS; index++) {
		exits.push(finished(new Worker(__filename, { workerData: { mode: "add", sab, index } })));
	}
	console.log("exit codes", await Promise.all(exits));
	const counters = new Int32Array(sab);
	console.log("add", Atomics.load(counters, 0), "sub", Atomics.load(counters, 1), "own", [...counters.slice(2)]);

	const ping = new SharedArrayBuffer(32);
	const cells = new Int32Array(ping);
	new Float64Array(ping, 8, 2)[0] = 21;
	const worker = new Worker(__filename, { workerData: { mode: "ping", sab: ping } });
	const exited = finished(worker);
	await new Promise((resolve) => worker.on("online", resolve));
	Atomics.store(cells, 0, 1);
	console.log("notified", Atomics.notify(cells, 0) <= 1);
	console.log("parent wait", Atomics.wait(cells, 1, 0, 10000) !== "timed-out", Atomics.load(cells, 1));
	console.log("ping exit", await exited, "doubled", new Float64Array(ping, 8, 2)[1]);

	const clone = structuredClone(ping);
	new Int32Array(clone)[7] = 77;
	console.log("clone shares", clone !== ping, clone instanceof SharedArrayBuffer, new Int32Array(ping)[7]);
	console.log("timed out", Atomics.wait(new Int32Array(new SharedArrayBuffer(4)), 0, 0, 20));
	console.log("not equal", Atomics.wait(cells, 0, 5, 0));
	console.log("nobody", Atomics.notify(cells, 3));
}
