// RUN: %tiers %s
// STDOUT-FILE: errors_exit.out
// ONLY: macos linux

// Errors and exits inside workers: an uncaught error becomes the parent's `error` event and
// exit code 1, an unhandled rejection likewise, process.exit ends only the worker,
// terminate() stops a busy worker, and a missing file reports an error.
const { Worker, isMainThread, workerData } = require("worker_threads");

if (isMainThread) {
	main();
} else if (workerData === "throw") {
	const error = new RangeError("thrown in the worker");
	error.extra = 42;
	throw error;
} else if (workerData === "callback") {
	setTimeout(() => {
		throw new TypeError("thrown from a timer");
	}, 1);
} else if (workerData === "reject") {
	Promise.reject(new Error("rejected in the worker"));
} else if (workerData === "exit") {
	process.on("exit", (code) => console.log("worker exit event", code));
	setTimeout(() => console.log("never printed"), 1000);
	process.exit(7);
} else if (workerData === "spin") {
	require("worker_threads").parentPort.postMessage("spinning");
	for (;;) {}
}

function observe(file, data) {
	return new Promise((resolve) => {
		const worker = new Worker(file, { workerData: data });
		const events = [];
		worker.on("error", (error) => events.push(`error ${error.constructor.name} ${error.name}: ${error.message}${error.extra === undefined ? "" : ` extra=${error.extra}`}`));
		worker.on("message", (value) => {
			events.push(`message ${value}`);
			if (value === "spinning") worker.terminate().then((code) => events.push(`terminated ${code}`));
		});
		worker.on("exit", (code) => {
			events.push(`exit ${code}`);
			setImmediate(() => resolve(events));
		});
	});
}

async function main() {
	for (const data of ["throw", "callback", "reject", "exit", "spin"]) {
		console.log(data, (await observe(__filename, data)).join(" | "));
	}
	const missing = await observe(`${__dirname}/no_such_worker.js`, null);
	console.log("missing", missing.length, missing[missing.length - 1]);
	console.log("parent still running");
}
