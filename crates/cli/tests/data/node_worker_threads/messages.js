// Messages between a parent and its workers: workerData, ordering, structured values,
// transferred ArrayBuffers, the online/message/exit events and the worker globals.
const { Worker, isMainThread, parentPort, workerData, threadId } = require("worker_threads");

if (isMainThread) {
	main();
} else if (workerData.mode === "echo") {
	parentPort.on("message", (value) => {
		if (value === "done") {
			parentPort.close();
			return;
		}
		parentPort.postMessage({ echo: value, threadId: threadId > 0, isMainThread });
	});
} else if (workerData.mode === "transfer") {
	parentPort.once("message", (buffer) => {
		const bytes = new Uint8Array(buffer);
		let sum = 0;
		for (const byte of bytes) sum += byte;
		const reply = new ArrayBuffer(4);
		new Uint8Array(reply).set([sum & 255, 9, 8, 7]);
		parentPort.postMessage(reply, [reply]);
		console.log("worker sent", reply.byteLength, reply.detached);
	});
} else if (workerData.mode === "quiet") {
	console.log("quiet worker ran with", JSON.stringify(workerData), process.argv.slice(2).join(","));
}

function run(data, options, steps) {
	return new Promise((resolve) => {
		const worker = new Worker(__filename, { workerData: data, ...options });
		const events = [];
		worker.on("online", () => events.push("online"));
		worker.on("message", (value) => steps(worker, value, events));
		worker.on("error", (error) => events.push(`error ${error.message}`));
		worker.on("exit", (code) => {
			events.push(`exit ${code}`);
			resolve(events);
		});
		steps(worker, undefined, events);
	});
}

async function main() {
	console.log("main", isMainThread, threadId, workerData, parentPort);
	const values = [1, "two", [3, { four: 4 }], new Map([["five", 5]]), new Set([6]), new Date(7), /eight/g, 9n, null, undefined];
	let next = 0;
	const echoed = await run({ mode: "echo" }, {}, (worker, value, events) => {
		if (value !== undefined) {
			const shown = value.echo instanceof Map || value.echo instanceof Set ? [...value.echo] : value.echo;
			events.push(`message ${typeof value.echo} ${JSON.stringify(shown, (_, v) => (typeof v === "bigint" ? `${v}n` : v))} ${value.threadId} ${value.isMainThread}`);
		}
		if (next < values.length) worker.postMessage(values[next++]);
		else if (next++ === values.length) worker.postMessage("done");
	});
	console.log(echoed.join("\n"));

	const source = new ArrayBuffer(8);
	new Uint8Array(source).set([1, 2, 3, 4, 5, 6, 7, 8]);
	const moved = await run({ mode: "transfer" }, {}, (worker, value, events) => {
		if (value === undefined) {
			worker.postMessage(source, [source]);
			events.push(`sent ${source.byteLength} ${source.detached}`);
		} else {
			events.push(`reply ${value.constructor.name} ${[...new Uint8Array(value)]}`);
		}
	});
	console.log(moved.join("\n"));

	const quiet = await run({ mode: "quiet", list: [1, 2] }, { argv: ["a", 2] }, () => {});
	console.log(quiet.join("\n"));
}
