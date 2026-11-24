// The web `Worker` global as Bun provides it: a `node:worker_threads` worker behind an
// EventTarget. `open` fires once the worker runs; `message` and `messageerror` arrive as
// `MessageEvent`s; `error` is an `ErrorEvent` carrying the worker's fatal error (nothing reports
// it when no listener cancels it, as in Bun); `close` is a `CloseEvent` whose `code` is the
// exit code, 0 after `terminate()` as in Bun. node:worker_threads sets up the worker's side
// (`self`, `postMessage`, `onmessage`).
//
// Options: `argv`, `env` and `workerData` as `node:worker_threads` takes them, and `ref: false`;
// `type`, `name`, `credentials` and `smol` are accepted and ignored. Not provided: `preload`.

import { CloseEvent, Event, EventTarget, MessageEvent, defineEventHandlers, uncaughtErrorEvent } from "internal:event-target";
import { codedError } from "internal:errors";
import { Worker as NodeWorker } from "node:worker_threads";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

/** Bun's `WorkerOptions`, as far as x2 honours them (see the module notes). */
type WorkerOptions = {
	argv?: unknown[];
	env?: Record<string, string> | symbol;
	workerData?: unknown;
	ref?: boolean;
	preload?: string | string[];
	type?: string;
	name?: string;
	credentials?: string;
	smol?: boolean;
};

/** A worker running `specifier` (a path or a `file:` URL) in a subinterpreter of its own. */
export class Worker extends EventTarget {
	declare onmessage: ((event: MessageEvent) => void) | null;
	declare onmessageerror: ((event: MessageEvent) => void) | null;
	declare onerror: ((event: Event) => void) | null;
	#worker: NodeWorker;
	#terminated = false;

	constructor(specifier: string | URL, options: WorkerOptions = {}) {
		super();
		if (options?.preload !== undefined) {
			throw codedError("ERR_NOT_IMPLEMENTED", "The Worker preload option is not implemented");
		}
		const worker = new NodeWorker(specifier, { argv: options?.argv, env: options?.env, workerData: options?.workerData });
		worker.on("online", () => this.dispatchEvent(new Event("open")));
		worker.on("message", (data: unknown) => this.dispatchEvent(new MessageEvent("message", { data })));
		worker.on("messageerror", (error: unknown) => this.dispatchEvent(new MessageEvent("messageerror", { data: error })));
		worker.on("error", (error: unknown) => this.dispatchEvent(uncaughtErrorEvent(error, { cancelable: true })));
		worker.on("exit", (exitCode: number) => {
			const code = this.#terminated ? 0 : exitCode;
			const reason = code === 0 ? "Worker terminated normally" : "Worker exited abnormally";
			this.dispatchEvent(new CloseEvent("close", { code, reason, wasClean: code === 0 }));
		});
		if (options?.ref === false) worker.unref();
		this.#worker = worker;
	}

	get threadId(): number {
		return this.#worker.threadId;
	}

	/** Posts a structured clone of `message`; `transfer` is a transfer list or `{ transfer }`. */
	postMessage(message: unknown, transfer?: Dynamic): void {
		this.#worker.postMessage(message, transfer);
	}

	/** Stops the worker at its next poll; `close` follows with code 0. */
	terminate(): void {
		this.#terminated = true;
		this.#worker.terminate();
	}

	ref(): void {
		this.#worker.ref();
	}

	unref(): void {
		this.#worker.unref();
	}
}

defineEventHandlers(Worker.prototype, ["message", "messageerror", "error"]);
