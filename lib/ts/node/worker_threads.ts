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
// Messages are native snapshots of plain data, or `internal:serialize` bytes with resources.
// `SharedArrayBuffer`s travel by store, so both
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
// A worker's global scope is Bun's: `self` is `globalThis`, `postMessage` posts to the parent,
// and `addEventListener`/`removeEventListener`/`dispatchEvent` and the `onmessage`,
// `onmessageerror`, `onerror` handlers belong to an EventTarget standing in for the scope.
// Its `message` listeners receive what the parent posts as `MessageEvent`s (alongside
// `parentPort`'s) and keep the worker alive as `parentPort` ones do; its `error` listeners see
// the worker's fatal error as an `ErrorEvent` before the parent does (cancelling it does not
// stop the report). No `unhandledrejection` event is dispatched.
//
// `MessageChannel` makes two native endpoints. Transferring one moves its still-native queue,
// including messages not yet read; `receiveMessageOnPort` polls a single entry synchronously.
//
// Not provided: `BroadcastChannel`, `markAsUntransferable`, `eval: true` workers, the `worker.stdin`/
// `stdout`/`stderr` streams and their options, `resourceLimits` enforcement and
// `getHeapSnapshot`.

import * as builtins from "py:builtins";
import { start_new_thread } from "py:_thread";
import * as posix from "py:posix";
import * as loop from "internal:loop";
import * as io from "internal:spawn";
import * as natives from "internal:worker";
import * as modules from "internal:modules";
import { codedError, invalidArgType } from "internal:errors";
import { isFileHandle, registerMessagePortTransfer } from "internal:clone";
import { deserialize, serialize } from "internal:serialize";
import { EventTarget, MessageEvent, defineEventHandlers, eventTargetListeners, uncaughtErrorEvent } from "internal:event-target";
import { EventEmitter } from "node:events";
import { SymbolFor } from "internal:primordials";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Message kinds (`internal:worker`). */
const MESSAGE = 0;
const INIT = 1;
const ONLINE = 2;
const ERROR = 3;
const EXIT = 4;

const CLOSE = 5;
const portToken = Symbol("MessagePort");
// Unlike process.nextTick, scheduling a microtask does not synchronously invoke async_hooks
// init observers in the middle of committing a batch of transferred ports.
const enqueueClose = queueMicrotask;

/** `internal:spawn` watch event: readable. */
const READABLE = 1;

/** An already-cloned message or a wire entry: kind, bytes, shared/moved buffers, exit code, moved ports. */
type Entry = [typeof MESSAGE, unknown] | [number, Uint8Array, Dynamic[], Dynamic[], number, Dynamic[], Dynamic[]?];
type Packed = { bytes: Uint8Array; shared: Dynamic[]; transfer: ArrayBuffer[]; ports: MessagePort[]; handles: Dynamic[]; files?: Dynamic[] };

let endpointOf: (value: unknown) => Endpoint | undefined;

export const SHARE_ENV: symbol = SymbolFor("nodejs.worker_threads.SHARE_ENV");

/** `setEnvironmentData`'s values, copied into every worker started afterwards. */
let environmentData = new Map<unknown, unknown>();

/** `transferList` is an iterable, or options with a `transfer` iterable. No ownership changes
 * here, including when a getter throws. Native code checks the handles again before commit. */
function pack(value: unknown, transferList: Dynamic, source?: MessagePort): Packed {
	const transfer: ArrayBuffer[] = [];
	const ports: MessagePort[] = [];
	const handles: Dynamic[] = [];
	let files: Dynamic[] | undefined;
	if (transferList != null) {
		if (typeof transferList !== "object" && typeof transferList !== "function") throw invalidArgType("transferList", "object", transferList);
		const list = typeof transferList[Symbol.iterator] === "function" ? transferList : transferList.transfer;
		if (list !== undefined) {
			const seen = new Set<unknown>();
			for (const item of list) {
				if (seen.has(item)) throw new DOMException("Transfer list contains duplicate", "DataCloneError");
				seen.add(item);
				const endpoint = endpointOf(item);
				if (endpoint !== undefined) {
					if (item === source || endpoint.closed) throw new DOMException("Cannot transfer source or detached MessagePort", "DataCloneError");
					ports.push(item);
					handles.push(endpoint.handle);
				} else if (item instanceof ArrayBuffer) transfer.push(item);
				else if (isFileHandle(item)) (files ??= []).push(item);
				else throw new DOMException("Found invalid value in transferList.", "DataCloneError");
			}
		}
	}
	const shared: Dynamic[] = [];
	const bytes = serialize(value, { shared, transfer, ports, files });
	return { bytes, shared, transfer, ports, handles, files };
}

/** The value an entry carries. */
function unpack(entry: Entry): unknown {
	if (entry.length === 2) return entry[1];
	const ports: MessagePort[] = [];
	for (const handle of entry[5]) ports.push(new MessagePort(portToken, handle));
	return deserialize(entry[1], { shared: entry[2], transfer: entry[3], ports, files: entry[6] });
}

/** Listener and ref state belong to the wrapper; queued messages never leave the native
 * endpoint until consumed. The native handle owns its reactor watch and removes it on move. */
class Endpoint {
	handle: Dynamic;
	started = false;
	referenced = false;
	closed = false;
	flushing = false;
	readonly #deliver: (entry: Entry) => void;
	readonly #onClose?: () => void;
	readonly #ready = () => this.flush();

	constructor(handle: Dynamic, deliver: (entry: Entry) => void, onClose?: () => void) {
		this.handle = handle;
		this.#deliver = deliver;
		this.#onClose = onClose;
	}

	listen(): void {
		if (!this.closed) natives.watch(this.handle, this.#ready, this.referenced);
	}

	flush(): void {
		if (this.flushing) return;
		this.flushing = true;
		try {
			// Bound work per turn. A nonempty queue keeps the fd readable, even when a
			// listener throws or the next message must be delivered in another interpreter.
			for (let i = 0; i < 1000 && !this.closed; i++) {
				const entry: Entry | undefined = natives.receive(this.handle, this.started);
				if (entry === undefined) break;
				this.#deliver(entry);
				loop.runMicrotasks();
			}
		} finally {
			this.flushing = false;
		}
	}

	post(value: unknown, transferList: unknown, source?: MessagePort): void {
		if (transferList == null && natives.tryPostData(this.handle, value)) return;
		const m = pack(value, transferList, source);
		natives.post(this.handle, m.bytes, m.shared, m.transfer, m.handles, m.files);
		detached(m.ports);
	}

	close(): void {
		if (this.closed) return;
		natives.close(this.handle);
		this.finish();
	}

	finish(): void {
		this.closed = true;
		this.referenced = false;
		if (this.#onClose !== undefined) enqueueClose(this.#onClose);
	}
}

/** The native move already detached these handles and disconnected their old watches. */
function detached(ports: MessagePort[]): void {
	for (let i = 0; i < ports.length; i++) endpointOf(ports[i])!.finish();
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
		try {
			io.setNonblocking(this.read, true);
			this.token = io.watch(this.read, READABLE, () => this.drain());
			io.setRef(this.token, false);
		} catch (error) {
			if (this.token !== undefined) io.unwatch(this.token);
			io.close(this.write); io.close(this.read);
			throw error;
		}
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

/** The absolute path of a worker's file (a path or a `file:` URL). `node:url` loads only for
 * a URL: every worker loads this module, and `node:url` with what it imports costs a few
 * milliseconds. */
function workerPath(filename: unknown): string {
	if (typeof filename === "object" && filename !== null && filename instanceof URL) {
		return modules.builtin("node:url").fileURLToPath(filename);
	}
	if (typeof filename !== "string") throw invalidArgType("filename", ["string", "URL"], filename);
	if (filename.startsWith("file:")) return modules.builtin("node:url").fileURLToPath(filename);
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
		// `_interpreters.create()` whose `site` waits for the worker's first Python import.
		const interpreter = natives.createInterpreter();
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
	#id: number;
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
		this.resourceLimits = { ...(options.resourceLimits ?? {}) };
		const m = pack(init, options.transferList);
		const [id, threadId, handle] = natives.open(path, argv, m.bytes, m.shared, m.transfer, m.handles, m.files);
		try {
			detached(m.ports);
			this.#id = id;
			this.threadId = threadId;
			this.#endpoint = new Endpoint(handle, (entry) => this.#receive(entry));
			this.#endpoint.started = true;
			this.#endpoint.referenced = true;
			this.#endpoint.listen();
			this.#stdout = new Relay("stdout");
			this.#stderr = new Relay("stderr");
			const out = this.#stdout.write;
			const err = this.#stderr.write;
			start_new_thread(() => runWorker(id, out, err), builtins.tuple([]));
		} catch (error) {
			// No worker thread can finish this channel. Release its INIT packet (and any
			// descriptors it owns) along with the parent's not-yet-handed-off relay pipes.
			natives.close(handle);
			natives.finish(id, null);
			if (this.#stdout) { io.close(this.#stdout.write); this.#stdout.close(); }
			if (this.#stderr) { io.close(this.#stderr.write); this.#stderr.close(); }
			throw error;
		}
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
		this.#endpoint.post(value, transferList);
	}

	/** Stops the worker as soon as possible; the promise settles with its exit code. */
	terminate(): Promise<number | undefined> {
		if (this.#exitCode !== undefined) return Promise.resolve(undefined);
		const { promise, resolve } = Promise.withResolvers<number>();
		this.#terminations.push(resolve);
		natives.terminate(this.#id);
		return promise;
	}

	ref(): void {
		this.#endpoint.referenced = true;
		this.#endpoint.listen();
	}

	unref(): void {
		this.#endpoint.referenced = false;
		this.#endpoint.listen();
	}
}

/** An entangled endpoint, initially paused. Only listening, explicitly referenced ports or
 * ports observing their peer's close need a reactor watch. */
export class MessagePort extends EventEmitter {
	#endpoint: Endpoint;

	static {
		endpointOf = (value: unknown) =>
			value !== null && typeof value === "object" && #endpoint in value ? (value as MessagePort).#endpoint : undefined;
	}

	constructor(token: symbol, handle: Dynamic) {
		super();
		if (token !== portToken) throw codedError("ERR_CONSTRUCT_CALL_INVALID", "Cannot construct MessagePort directly", TypeError);
		this.#endpoint = new Endpoint(handle, (entry) => {
			if (entry[0] === CLOSE) {
				this.#endpoint.close();
				return;
			}
			let value: unknown;
			try {
				value = unpack(entry);
			} catch (error) {
				this.emit("messageerror", error);
				return;
			}
			this.emit("message", value);
		}, () => this.emit("close"));
		this.on("newListener", (type: unknown) => {
			if (type === "message" && this.listenerCount("message") === 0 && !this.#endpoint.closed) {
				this.#endpoint.started = true;
				this.#endpoint.referenced = true;
				this.#endpoint.listen();
			} else if (type === "close") this.#endpoint.listen();
		});
		this.on("removeListener", (type: unknown) => {
			if (type === "message" && this.listenerCount("message") === 0) {
				this.#endpoint.started = false;
				this.#endpoint.referenced = false;
			}
			if (type === "message" || type === "close") this.#updateWatch();
		});
	}

	#updateWatch(): void {
		const ep = this.#endpoint;
		if (ep.closed) return;
		if (ep.started || ep.referenced || this.listenerCount("close") > 0) ep.listen();
		else natives.unwatch(ep.handle);
	}

	postMessage(value: unknown, transferList: unknown = undefined): void {
		if (!arguments.length) throw codedError("ERR_MISSING_ARGS", "Not enough arguments to MessagePort.postMessage", TypeError);
		this.#endpoint.post(value, transferList, this);
	}

	start(): void {
		if (this.#endpoint.closed) return;
		this.#endpoint.started = true;
		this.#updateWatch();
	}

	close(callback?: () => void): void {
		if (typeof callback === "function") this.once("close", callback);
		this.#endpoint.close();
	}

	ref(): void {
		if (this.#endpoint.closed) return;
		this.#endpoint.referenced = true;
		this.#updateWatch();
	}

	unref(): void {
		this.#endpoint.referenced = false;
		this.#updateWatch();
	}

	hasRef(): boolean {
		return this.#endpoint.referenced;
	}
}

export class MessageChannel {
	readonly port1: MessagePort;
	readonly port2: MessagePort;

	constructor() {
		const [a, b] = natives.pair();
		this.port1 = new MessagePort(portToken, a);
		this.port2 = new MessagePort(portToken, b);
	}
}

export function receiveMessageOnPort(port: MessagePort): { message: unknown } | undefined {
	const endpoint = endpointOf(port);
	if (endpoint === undefined) throw invalidArgType("port", "MessagePort", port);
	const entry: Entry | undefined = natives.receive(endpoint.handle, true);
	if (entry === undefined) return undefined;
	if (entry[0] === CLOSE) {
		endpoint.close();
		return undefined;
	}
	return { message: unpack(entry) };
}

// The brand is also how `internal:serialize` recognizes a port.
const isMessagePort = (value: unknown): boolean => endpointOf(value) !== undefined;
registerMessagePortTransfer(isMessagePort, (ports: MessagePort[]) => {
	const handles: Dynamic[] = [];
	for (let i = 0; i < ports.length; i++) handles.push(endpointOf(ports[i])!.handle);
	const moved: Dynamic[] = natives.movePorts(handles);
	detached(ports);
	const out: MessagePort[] = [];
	for (let i = 0; i < moved.length; i++) out.push(new MessagePort(portToken, moved[i]));
	return out;
});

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

/** A worker's global scope (see the module notes): relays `port`'s messages while it has
 * `message` listeners. */
class WorkerScope extends EventTarget {
	#port: MessagePort;
	#relaying = false;
	#relay = (data: unknown): void => {
		this.dispatchEvent(new MessageEvent("message", { data }));
		// A `once` listener may have been the last one.
		this.#sync();
	};

	constructor(port: MessagePort) {
		super();
		this.#port = port;
		port.on("messageerror", (error: unknown) => this.dispatchEvent(new MessageEvent("messageerror", { data: error })));
	}

	addEventListener(type: string, callback: Dynamic, options?: Dynamic): void {
		super.addEventListener(type, callback, options);
		this.#sync();
	}

	removeEventListener(type: string, callback: Dynamic, options?: Dynamic): void {
		super.removeEventListener(type, callback, options);
		this.#sync();
	}

	#sync(): void {
		const listening = eventTargetListeners(this, "message").length > 0;
		if (listening === this.#relaying) return;
		this.#relaying = listening;
		if (listening) this.#port.on("message", this.#relay);
		else this.#port.off("message", this.#relay);
	}
}

/** Makes `globalThis` the worker scope that posts to and hears from `port`. */
function installScope(port: MessagePort): WorkerScope {
	const scope = new WorkerScope(port);
	const global: Dynamic = globalThis;
	global.self = globalThis;
	global.postMessage = (message: unknown, transfer?: unknown) => port.postMessage(message, transfer);
	global.addEventListener = scope.addEventListener.bind(scope);
	global.removeEventListener = scope.removeEventListener.bind(scope);
	global.dispatchEvent = scope.dispatchEvent.bind(scope);
	defineEventHandlers(globalThis, ["message", "messageerror", "error"], () => scope);
	return scope;
}

/** Sets up this interpreter's side of worker channel `id`: its options, `parentPort`, the
 * error report to the parent, and the `online` message. */
function startWorker(): void {
	const handle = natives.workerPort();
	const first: Entry | undefined = natives.receive(handle, true);
	if (first === undefined || first[0] !== INIT) throw new Error("node:worker_threads: the worker's options are missing");
	const init: Dynamic = unpack(first);
	workerData = init.workerData === undefined ? null : init.workerData;
	if (init.env !== undefined) process.env = init.env;
	environmentData = init.environmentData;
	parentPort = new MessagePort(portToken, handle);
	const scope = installScope(parentPort);
	// Install the unreferenced startup watch so terminate() can wake a parked worker even
	// if it subsequently closes or transfers parentPort.
	endpointOf(parentPort)!.listen();
	// Like Node's `serializeError`: the error with its own enumerable properties (`code`,
	// custom fields), which the structured clone of an error drops; an error that cannot be
	// cloned goes as an `Error` with its text.
	loop.setFatalHandler((reason: unknown) => {
		scope.dispatchEvent(uncaughtErrorEvent(reason));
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
		natives.report(bytes);
	});
	natives.report();
}

if (context !== null) startWorker();

export default {
	Worker,
	MessagePort,
	MessageChannel,
	receiveMessageOnPort,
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
