// node:worker_threads — `Worker`, `isMainThread`, `parentPort`, `workerData`, `threadId`,
// `resourceLimits`, `SHARE_ENV` and the environment data (Node.js lib/worker_threads.js,
// lib/internal/worker.js, lib/internal/worker/io.js). ADR 0194.
//
// A worker is a subinterpreter with its own GIL, so workers run in parallel with their parent
// and each other. `new Worker(file)` opens an `internal:worker` channel, queues the worker's
// options (`workerData`, `env`, the environment data) as its first message, and starts a
// thread that creates the subinterpreter through Python's `_interpreters` (the same machinery
// as `concurrent.interpreters`), runs `_x2.run_js_worker` there (the file as the worker's
// main program, `process.argv` `[execPath, file, ...argv]`), destroys it, and queues the exit
// code for the parent.
//
// Messages are `internal:serialize` bytes: `SharedArrayBuffer`s travel by store, so both
// sides see the same memory (and `Atomics.wait`/`notify` work across them); `ArrayBuffer`s in
// the transfer list move without a copy and are detached at the sender. Each side's reactor
// watches its end of the channel; messages arrive as macrotasks, a microtask checkpoint after
// each. The parent's channel keeps it alive until the worker exits (`unref()` stops that); the
// worker's `parentPort` keeps the worker alive while it has `message` listeners.
//
// In a worker, an error nothing handles (uncaught, an unhandled rejection, a throwing main)
// becomes the parent's `error` event and the worker exits with code 1; `process.exit(code)`
// ends only the worker; `terminate()` stops it at its next poll with code 1.
//
// As in Node, a worker's output goes through its parent: the worker's `sys.stdout` and
// `sys.stderr` (behind `process.stdout`, `console`) are line-buffered pipes whose other ends
// the parent copies to its own `process.stdout`/`process.stderr` as data arrives, and drains
// before the `exit` event. A pipe holds 64 KiB: a worker writing more blocks until its parent
// reads, which it cannot while it blocks in `Atomics.wait`.
//
// Not provided: `MessageChannel`, `BroadcastChannel`, transferring `MessagePort`s,
// `receiveMessageOnPort`, `markAsUntransferable`, `eval: true` workers, the `worker.stdin`/
// `stdout`/`stderr` streams and their options, `resourceLimits` enforcement and
// `getHeapSnapshot`.

import * as builtins from "py:builtins";
import { start_new_thread } from "py:_thread";
import * as posix from "py:posix";
import * as loop from "internal:loop";
import * as io from "internal:spawn";
import * as natives from "internal:worker";
import { codedError, invalidArgType } from "internal:errors";
import { deserialize, serialize } from "internal:serialize";
import { EventEmitter } from "node:events";
import { fileURLToPath } from "node:url";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Message kinds (`internal:worker`). */
const MESSAGE = 0;
const INIT = 1;
const ONLINE = 2;
const ERROR = 3;
const EXIT = 4;

/** Channel sides: the one the parent receives on, and the worker's. */
const PARENT = 0;
const WORKER = 1;

/** `internal:spawn` watch event: readable. */
const READABLE = 1;

/** A received message: kind, bytes, shared buffers, transferred buffers, exit code. */
type Entry = [number, Uint8Array, Dynamic[], Dynamic[], number];

export const SHARE_ENV: symbol = Symbol.for("nodejs.worker_threads.SHARE_ENV");

/** `setEnvironmentData`'s values, copied into every worker started afterwards. */
let environmentData = new Map<unknown, unknown>();

/** `value`'s bytes and the buffers that go beside them; `transferList` is an array or `{ transfer }`. */
function pack(value: unknown, transferList: unknown): [Uint8Array, Dynamic[], Dynamic[]] {
	const transfer: Dynamic[] = [];
	if (transferList !== undefined && transferList !== null) {
		const list: Dynamic = Array.isArray(transferList) ? transferList : (transferList as Dynamic).transfer;
		for (const item of list ?? []) {
			if (!(item instanceof ArrayBuffer)) throw new DOMException("Found invalid value in transferList.", "DataCloneError");
			if (transfer.includes(item)) throw new DOMException("Transfer list contains duplicate", "DataCloneError");
			transfer.push(item);
		}
	}
	const shared: Dynamic[] = [];
	const bytes = serialize(value, { shared, transfer });
	return [bytes, shared, transfer];
}

/** The value an entry carries. */
function unpack(entry: Entry): unknown {
	return deserialize(entry[1], { shared: entry[2], transfer: entry[3] });
}

/** One side's end of a channel: its reactor watch and the messages not delivered yet. */
class Endpoint {
	id: number;
	side: number;
	token = -1;
	pending: Entry[] = [];
	/** Messages are delivered only once started (a worker's `parentPort` starts on its first listener). */
	started = true;
	flushing = false;
	deliver: (entry: Entry) => void;

	constructor(id: number, side: number, deliver: (entry: Entry) => void) {
		this.id = id;
		this.side = side;
		this.deliver = deliver;
	}

	listen(referenced: boolean): void {
		this.token = io.watch(natives.fd(this.id, this.side), READABLE, () => {
			for (const entry of natives.receive(this.id, this.side)) this.pending.push(entry);
			this.flush();
		});
		if (!referenced) io.setRef(this.token, false);
	}

	setRef(referenced: boolean): void {
		if (this.token >= 0) io.setRef(this.token, referenced);
	}

	/** Delivers the pending messages, each followed by a microtask checkpoint. A listener that
	 * throws leaves the rest for the next turn. */
	flush(): void {
		if (this.flushing) return;
		this.flushing = true;
		try {
			while (this.started && this.token >= 0 && this.pending.length > 0) {
				this.deliver(this.pending.shift() as Entry);
				loop.runMicrotasks();
			}
		} finally {
			this.flushing = false;
			if (this.started && this.token >= 0 && this.pending.length > 0) setImmediate(() => this.flush());
		}
	}

	close(): void {
		if (this.token < 0) return;
		io.unwatch(this.token);
		this.token = -1;
		natives.release(this.id, this.side);
	}
}

/** A worker's stdout or stderr: the pipe it writes, copied to the parent's stream. */
class Relay {
	read: number;
	write: number;
	stream: "stdout" | "stderr";
	token: number;

	constructor(stream: "stdout" | "stderr") {
		const ends: Dynamic = io.pipe();
		if (typeof ends === "number") throw new Error(`node:worker_threads: pipe failed (errno ${-ends})`);
		this.read = ends[0];
		this.write = ends[1];
		this.stream = stream;
		io.setNonblocking(this.read, true);
		this.token = io.watch(this.read, READABLE, () => this.drain());
		io.setRef(this.token, false);
	}

	/** Copies what the worker wrote so far. */
	drain(): void {
		for (;;) {
			const chunk: Dynamic = io.read(this.read, 65536);
			if (chunk === null || typeof chunk === "number") return;
			process[this.stream].write(chunk);
		}
	}

	/** After the worker ended: copies the rest and closes the pipe. */
	close(): void {
		this.drain();
		io.unwatch(this.token);
		io.close(this.read);
	}
}

/** The absolute path of a worker's file (a path or a `file:` URL). */
function workerPath(filename: unknown): string {
	if (filename instanceof URL) return fileURLToPath(filename);
	if (typeof filename !== "string") throw invalidArgType("filename", ["string", "URL"], filename);
	if (filename.startsWith("file:")) return fileURLToPath(filename);
	if (filename.startsWith("/")) return filename;
	if (filename.startsWith("./") || filename.startsWith("../")) {
		const parts: string[] = [];
		for (const part of `${posix.getcwd()}/${filename}`.split("/")) {
			if (part === "" || part === ".") continue;
			if (part === "..") parts.pop();
			else parts.push(part);
		}
		return `/${parts.join("/")}`;
	}
	throw codedError(
		"ERR_WORKER_PATH",
		`The worker script or module filename must be an absolute path or a relative path starting with './' or '../'. Received "${filename}"`,
		TypeError,
	);
}

/** Runs on the worker's own thread: creates its subinterpreter, runs the worker there with its
 * output on the relay pipes `out` and `err`, destroys it, closes the pipes' write ends, and
 * queues the exit code (and the error that kept the worker from running) for the parent. */
function runWorker(id: number, out: number, err: number): void {
	const stream = (fd: number) => `open(${fd}, "w", buffering=1, encoding="utf-8", errors="backslashreplace", closefd=False)`;
	const script = [
		"import sys, _x2",
		`sys.stdout = ${stream(out)}`,
		`sys.stderr = ${stream(err)}`,
		"try:",
		`    _x2.run_js_worker(${id})`,
		"finally:",
		"    sys.stdout.flush()",
		"    sys.stderr.flush()",
		"",
	].join("\n");
	let failure: string | null = null;
	try {
		const interpreters: Dynamic = builtins.__import__("_interpreters");
		const interpreter = interpreters.create();
		try {
			const info = interpreters.exec(interpreter, script);
			if (info !== null && info !== undefined) failure = String(info.formatted ?? info);
		} finally {
			interpreters.destroy(interpreter);
		}
	} catch (error) {
		failure = String(error);
	} finally {
		io.close(out);
		io.close(err);
	}
	natives.finish(id, failure === null ? null : serialize({ error: new Error(failure), extra: {} }));
}

export class Worker extends EventEmitter {
	threadId: number;
	resourceLimits: Dynamic;
	#endpoint: Endpoint;
	#stdout: Relay;
	#stderr: Relay;
	#exitCode: number | undefined = undefined;
	#terminations: ((code: number) => void)[] = [];

	constructor(filename: unknown, options: Dynamic = {}) {
		super();
		if (options === null || typeof options !== "object") throw invalidArgType("options", "Object", options);
		if (options.eval === true) {
			throw codedError(
				"ERR_FEATURE_UNAVAILABLE_ON_PLATFORM",
				"The feature Worker eval is unavailable on the current platform, which is being used to run Node.js",
				TypeError,
			);
		}
		const path = workerPath(filename);
		if (options.argv !== undefined && !Array.isArray(options.argv)) throw invalidArgType("options.argv", "Array", options.argv);
		const argv: string[] = (options.argv ?? []).map(String);
		let env: Dynamic;
		if (options.env === SHARE_ENV) env = undefined;
		else if (options.env === undefined || options.env === null) env = { ...process.env };
		else if (typeof options.env === "object") {
			env = {};
			for (const key in options.env) env[key] = String(options.env[key]);
		} else throw invalidArgType("options.env", ["Object", "SHARE_ENV"], options.env);
		const init = { workerData: options.workerData, env, environmentData };
		const [bytes, shared, transfer] = pack(init, options.transferList);
		const [id, threadId] = natives.open(path, argv);
		natives.post(id, WORKER, INIT, bytes, shared, transfer);
		this.threadId = threadId;
		this.resourceLimits = { ...(options.resourceLimits ?? {}) };
		this.#endpoint = new Endpoint(id, PARENT, (entry) => this.#receive(entry));
		this.#endpoint.listen(true);
		this.#stdout = new Relay("stdout");
		this.#stderr = new Relay("stderr");
		const out = this.#stdout.write;
		const err = this.#stderr.write;
		start_new_thread(() => runWorker(id, out, err), builtins.tuple([]));
	}

	#receive(entry: Entry): void {
		switch (entry[0]) {
			case ONLINE:
				this.emit("online");
				return;
			case MESSAGE: {
				let value: unknown;
				try {
					value = unpack(entry);
				} catch (error) {
					this.emit("messageerror", error);
					return;
				}
				this.emit("message", value);
				return;
			}
			case ERROR: {
				const report: Dynamic = unpack(entry);
				const error = report.error;
				if (error !== null && typeof error === "object") Object.assign(error, report.extra);
				this.emit("error", error);
				return;
			}
			case EXIT: {
				const code = entry[4];
				this.#exitCode = code;
				this.#endpoint.close();
				this.#stdout.close();
				this.#stderr.close();
				this.threadId = -1;
				for (const resolve of this.#terminations.splice(0)) resolve(code);
				this.emit("exit", code);
				return;
			}
		}
	}

	postMessage(value: unknown, transferList: unknown = undefined): void {
		if (this.#exitCode !== undefined) return;
		const [bytes, shared, transfer] = pack(value, transferList);
		natives.post(this.#endpoint.id, WORKER, MESSAGE, bytes, shared, transfer);
	}

	/** Stops the worker as soon as possible; the promise settles with its exit code. */
	terminate(): Promise<number | undefined> {
		if (this.#exitCode !== undefined) return Promise.resolve(undefined);
		const { promise, resolve } = Promise.withResolvers<number>();
		this.#terminations.push(resolve);
		natives.terminate(this.#endpoint.id);
		return promise;
	}

	ref(): void {
		this.#endpoint.setRef(true);
	}

	unref(): void {
		this.#endpoint.setRef(false);
	}
}

/** A worker's `parentPort`: messages to and from its parent. */
export class MessagePort extends EventEmitter {
	#endpoint: Endpoint;

	constructor(id: number) {
		super();
		this.#endpoint = new Endpoint(id, WORKER, (entry) => {
			let value: unknown;
			try {
				value = unpack(entry);
			} catch (error) {
				this.emit("messageerror", error);
				return;
			}
			this.emit("message", value);
		});
		this.#endpoint.started = false;
		this.#endpoint.listen(false);
		this.on("newListener", (type: unknown) => {
			if (type === "message" || type === "messageerror") {
				this.ref();
				this.start();
			}
		});
		this.on("removeListener", (type: unknown) => {
			if ((type === "message" || type === "messageerror") && this.listenerCount("message") + this.listenerCount("messageerror") === 0) {
				this.unref();
			}
		});
	}

	/** Takes the messages already queued (they arrived before the port existed). */
	adopt(entries: Entry[]): void {
		for (const entry of entries) this.#endpoint.pending.push(entry);
	}

	postMessage(value: unknown, transferList: unknown = undefined): void {
		if (this.#endpoint.token < 0) return;
		const [bytes, shared, transfer] = pack(value, transferList);
		natives.post(this.#endpoint.id, PARENT, MESSAGE, bytes, shared, transfer);
	}

	/** Begins delivering messages, from the next turn on. */
	start(): void {
		if (this.#endpoint.started) return;
		this.#endpoint.started = true;
		setImmediate(() => this.#endpoint.flush());
	}

	close(): void {
		if (this.#endpoint.token < 0) return;
		this.#endpoint.close();
		loop.nextTick(() => this.emit("close"));
	}

	ref(): void {
		this.#endpoint.setRef(true);
	}

	unref(): void {
		this.#endpoint.setRef(false);
	}
}

export function setEnvironmentData(key: unknown, value: unknown): void {
	if (value === undefined) environmentData.delete(key);
	else environmentData.set(key, value);
}

export function getEnvironmentData(key: unknown): unknown {
	return environmentData.get(key);
}

const context: Dynamic = natives.context();

export const isMainThread: boolean = context === null;
export const threadId: number = context === null ? 0 : context[1];
export const resourceLimits: Dynamic = {};
export let workerData: unknown = null;
export let parentPort: MessagePort | null = null;

/** Sets up this interpreter's side of worker channel `id`: its options, `parentPort`, the
 * error report to the parent, and the `online` message. */
function startWorker(id: number): void {
	const entries: Entry[] = natives.receive(id, WORKER);
	const first = entries.shift();
	if (first === undefined || first[0] !== INIT) throw new Error("node:worker_threads: the worker's options are missing");
	const init: Dynamic = unpack(first);
	workerData = init.workerData === undefined ? null : init.workerData;
	if (init.env !== undefined) process.env = init.env;
	environmentData = init.environmentData;
	const port = new MessagePort(id);
	port.adopt(entries);
	parentPort = port;
	// Like Node's `serializeError`: the error with its own enumerable properties (`code`,
	// custom fields), which the structured clone of an error drops; an error that cannot be
	// cloned goes as an `Error` with its text.
	loop.setFatalHandler((reason: unknown) => {
		const extra: Dynamic = {};
		if (reason !== null && typeof reason === "object") {
			try {
				for (const key in reason) if (Object.hasOwn(reason, key)) extra[key] = (reason as Dynamic)[key];
			} catch {
				// A getter threw or the object is not a JS object: send the error alone.
			}
		}
		let bytes: Uint8Array;
		try {
			bytes = serialize({ error: reason, extra });
		} catch {
			try {
				bytes = serialize({ error: reason, extra: {} });
			} catch {
				bytes = serialize({ error: new Error(String(reason)), extra: {} });
			}
		}
		natives.post(id, PARENT, ERROR, bytes, [], []);
	});
	natives.post(id, PARENT, ONLINE, null, [], []);
}

if (context !== null) startWorker(context[0]);

export default {
	Worker,
	MessagePort,
	isMainThread,
	get parentPort() {
		return parentPort;
	},
	get workerData() {
		return workerData;
	},
	threadId,
	resourceLimits,
	SHARE_ENV,
	setEnvironmentData,
	getEnvironmentData,
};
