// RUN: %tiers %s
// STDOUT-FILE: web_worker.bun.out
// ONLY: macos linux

// Bun's web `Worker` global and the worker-side `self` scope: the open/message/error/close
// events and their classes, `onmessage` handlers on both sides, `postMessage` transfers,
// `argv`/`workerData` options, errors, exit codes and `terminate()`.
const { isMainThread, workerData } = require("worker_threads");

if (isMainThread) main();
else worker(process.argv[2]);

function worker(mode) {
	if (mode === "echo") {
		postMessage(["scope", typeof self, self === globalThis, typeof postMessage, typeof addEventListener, onmessage]);
		self.onmessage = (event) => {
			if (event.data === "done") {
				self.onmessage = null;
				return;
			}
			if (event.data instanceof ArrayBuffer) {
				postMessage(new Uint8Array(event.data).join(","));
				return;
			}
			postMessage({ echo: event.data, cls: event.constructor.name, type: event.type, ports: event.ports.length });
		};
	} else if (mode === "listener") {
		const seen = [];
		const listener = (event) => {
			seen.push(event.data);
			if (seen.length === 2) {
				removeEventListener("message", listener);
				postMessage(seen);
			}
		};
		addEventListener("message", listener);
	} else if (mode === "throw") {
		addEventListener("error", (event) => postMessage(["scope error", event.constructor.name, event.message.includes("worker boom")]));
		throw new Error("worker boom");
	} else if (mode === "exit") {
		process.exit(7);
	} else if (mode === "quiet") {
		postMessage(`quiet ${JSON.stringify(workerData)}`);
	} else if (mode === "bare") {
		// A bare assignment: `onmessage` is an accessor of the worker's global object, so
		// the setter installs the handler the scope's getter then reports.
		onmessage = (event) => postMessage(["bare", event.data]);
		postMessage(["installed", typeof onmessage, globalThis.onmessage === onmessage, onmessage === null]);
	} else if (mode === "park") {
		self.onmessage = () => {};
		postMessage("parked");
	}
}

function start(mode, options = {}) {
	const worker = new Worker(__filename, { ...options, argv: [mode] });
	const log = (...args) => console.log(mode, ...args);
	const { promise, resolve } = Promise.withResolvers();
	worker.addEventListener("open", (event) => log("open", event.constructor.name));
	worker.addEventListener("close", (event) => {
		log("close", event.constructor.name, event.code, JSON.stringify(event.reason), event.wasClean);
		resolve();
	});
	return { worker, log, closed: promise };
}

async function main() {
	console.log(typeof Worker, typeof MessageEvent, typeof ErrorEvent, typeof CloseEvent);
	const message = new MessageEvent("message", { data: { a: 1 }, lastEventId: "7" });
	console.log("MessageEvent", message.type, JSON.stringify(message.data), JSON.stringify(message.origin), message.lastEventId, message.source, message.ports.length, Object.isFrozen(message.ports), message instanceof Event);
	const empty = new MessageEvent("x");
	console.log("MessageEvent defaults", empty.data, JSON.stringify(empty.origin), JSON.stringify(empty.lastEventId), empty.source, empty.ports.length);
	const error = new ErrorEvent("error", { message: "m", filename: "f.js", lineno: 2, colno: 3, error: 5, cancelable: true });
	console.log("ErrorEvent", error.type, error.message, error.filename, error.lineno, error.colno, error.error, error.cancelable, error instanceof Event);
	const blank = new ErrorEvent("error");
	console.log("ErrorEvent defaults", JSON.stringify(blank.message), JSON.stringify(blank.filename), blank.lineno, blank.colno, blank.error);
	const close = new CloseEvent("close", { code: 1000, reason: "bye", wasClean: true });
	console.log("CloseEvent", close.type, close.code, close.reason, close.wasClean, close instanceof Event);
	const shut = new CloseEvent("close");
	console.log("CloseEvent defaults", shut.code, JSON.stringify(shut.reason), shut.wasClean);

	{
		const { worker, log, closed } = start("echo");
		console.log("worker", typeof worker.threadId, typeof worker.terminate, typeof worker.ref, typeof worker.unref, worker instanceof EventTarget, worker.onmessage);
		let replies = 0;
		worker.onmessage = (event) => {
			log("message", event.constructor.name, event.type, JSON.stringify(event.data));
			if (++replies === 4) worker.postMessage("done");
		};
		worker.postMessage({ n: 1, list: [1, "two"] });
		worker.postMessage("second");
		const buffer = new Uint8Array([3, 4, 5]).buffer;
		worker.postMessage(buffer, [buffer]);
		log("transferred", buffer.byteLength);
		await closed;
	}
	{
		const { worker, log, closed } = start("listener");
		worker.addEventListener("message", (event) => log("message", JSON.stringify(event.data)));
		worker.postMessage("a");
		worker.postMessage("b");
		await closed;
	}
	{
		const { worker, log, closed } = start("quiet", { workerData: { k: [1, 2] } });
		worker.addEventListener("message", (event) => log("message", event.data));
		await closed;
	}
	{
		const { worker, log, closed } = start("throw");
		worker.onmessage = (event) => log("message", JSON.stringify(event.data));
		worker.onerror = (event) => {
			log("error", event.constructor.name, event.type, typeof event.message, event.message.includes("worker boom"));
			event.preventDefault();
		};
		await closed;
	}
	{
		const { closed } = start("exit");
		await closed;
	}
	{
		const { worker, log, closed } = start("bare");
		worker.onmessage = (event) => {
			log("message", JSON.stringify(event.data));
			log("terminate returns", worker.terminate());
		};
		await closed;
	}
	{
		const { worker, log, closed } = start("park");
		worker.onmessage = (event) => {
			log("message", event.data);
			log("terminate returns", worker.terminate());
		};
		await closed;
	}
}
