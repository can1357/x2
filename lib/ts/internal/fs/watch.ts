// Async iteration over OS filesystem notifications, and the native watch shared with
// `fs.watch`. The native subscription buffers no JS values off-thread; its callback runs
// on the registering event loop.
import { Buffer } from "node:buffer";
import { basename } from "node:path";
import { AbortError, codedError, invalidArgType, invalidArgValue, uvException } from "internal:errors";
import { startWatch, stopWatch } from "internal:fs";
import { compileGlob, matchCompiledGlob } from "internal:fs/glob";
import { holdWork, releaseWork } from "internal:loop";
import { validateAbortSignal, validateBoolean, validateInteger, validateOneOf } from "internal:validators";

// biome-ignore lint/suspicious/noExplicitAny: native Python bytes, errors and public JS options are dynamic.
type Dynamic = any;
type Change = { eventType: "rename" | "change"; filename: string | Buffer | null };
type Result = IteratorResult<Change>;
type Waiter = { resolve: (result: Result) => void; reject: (reason: unknown) => void };

/** Where a native subscription delivers its decoded notifications. */
interface WatchSink {
	event(eventType: "rename" | "change", filename: string | Buffer | null): void;
	error(error: Error): void;
}

/** A live native watch: `close()` stops it, `ref()`/`unref()` toggle process liveness. */
export interface PathWatch {
	close(): Promise<void>;
	ref(): void;
	unref(): void;
}

function ignoreMatcher(ignore: Dynamic): ((filename: string) => boolean) | undefined {
	if (ignore == null) return undefined;
	const matchers: ((filename: string) => boolean)[] = [];
	for (const rule of Array.isArray(ignore) ? ignore : [ignore]) {
		if (typeof rule === "string") {
			if (rule === "") throw invalidArgValue("options.ignore", rule);
			const compiled = compileGlob(rule);
			const matchBase = !rule.includes("/") && !rule.includes("\\");
			matchers.push((name) => matchCompiledGlob(matchBase ? basename(name) : name, compiled));
		} else if (rule instanceof RegExp) {
			matchers.push((name) => RegExp.prototype.exec.call(rule, name) !== null);
		} else if (typeof rule === "function") {
			matchers.push(rule);
		} else {
			throw invalidArgType("options.ignore", ["string", "RegExp", "function"], rule);
		}
	}
	return (name) => matchers.some((matches) => matches(name));
}

/**
 * Registers `path` with the native watcher, decoding every notification into Node's
 * `(eventType, filename)` pair and mapping a failure onto Node's `watch` error. The native
 * subscription is always unreferenced; `ref`/`unref` instead hold the host's work counter,
 * so they keep working after registration (a watcher created unreferenced stays so).
 */
export function openWatch(path: string, options: Dynamic, sink: WatchSink): PathWatch {
	const { persistent = true, recursive = false, encoding = "utf8" } = options ?? {};
	validateBoolean(persistent, "options.persistent");
	validateBoolean(recursive, "options.recursive");
	if (encoding && encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw invalidArgValue("encoding", encoding, "is invalid encoding");
	const buffer = encoding === "buffer";
	const utf8 = !encoding || encoding === "utf8" || encoding === "utf-8";
	let opening: Promise<number> | undefined;
	let closing: Promise<void> | undefined;
	let referenced = persistent;
	let holding = false;

	/** Mirror `referenced` into the host's liveness counter, once (never after `close`). */
	function applyRef(): void {
		const want = referenced && closing === undefined;
		if (want === holding) return;
		holding = want;
		if (want) holdWork();
		else releaseWork();
	}
	function close(): Promise<void> {
		if (closing) return closing;
		// Closing can race registration, e.g. `close()` in the same turn as `watch()`.
		// Remove the eventual successful registration even in that case.
		closing = opening ? opening.then((id) => stopWatch(id), () => undefined) : Promise.resolve();
		applyRef();
		return closing;
	}
	function fail(error: unknown): void {
		if (closing) return;
		void close();
		try {
			uvException(error, "watch", path);
		} catch (mapped) {
			(mapped as Dynamic).filename = path;
			sink.error(mapped as Error);
		}
	}
	function onchange(event: Dynamic): void {
		if (closing) return;
		if (event[0] === 0) {
			fail(event[1]);
			return;
		}
		let filename: string | Buffer | null;
		try {
			const bytes = event[1];
			filename = bytes === null ? null : buffer ? Buffer.from(bytes) : utf8 ? bytes.decode("utf-8", "replace") : Buffer.from(bytes).toString(encoding);
		} catch (err) {
			fail(err);
			return;
		}
		// A listener that throws is the caller's uncaught error, not a broken subscription.
		sink.event(event[0] === 1 ? "rename" : "change", filename);
	}
	// Enqueue the registration first, then hold: holding before it would keep the host alive
	// for a watch the native side has not accepted yet.
	opening = startWatch(path, recursive, false, onchange);
	opening.catch(fail);
	applyRef();
	return {
		close,
		ref(): void { referenced = true; applyRef(); },
		unref(): void { referenced = false; applyRef(); },
	};
}

/** `path` has already been converted by node:fs's shared path validator. */
export function watchPath(path: string, options?: Dynamic): AsyncIterableIterator<Change> {
	if (typeof options === "string") options = { encoding: options };
	if (options != null && typeof options !== "object") throw invalidArgType("options", ["string", "Object"], options);
	const { signal, maxQueue = 2048, overflow = "ignore", ignore } = options ?? {};
	validateInteger(maxQueue, "options.maxQueue");
	validateOneOf(overflow, "options.overflow", ["ignore", "error"]);
	validateAbortSignal(signal, "options.signal");
	const ignored = ignoreMatcher(ignore);
	const queued: Change[] = [];
	const waiters: Waiter[] = [];
	let watch: PathWatch | undefined;
	let failure: { reason: unknown } | undefined;
	const done = (): Result => ({ value: undefined, done: true });

	function close(): Promise<void> {
		signal?.removeEventListener("abort", abort);
		queued.length = 0;
		for (const waiter of waiters) waiter.resolve(done());
		waiters.length = 0;
		const current = watch;
		watch = undefined;
		return current?.close() ?? Promise.resolve();
	}
	function fail(reason: unknown): void {
		if (failure !== undefined) return;
		const first = waiters.shift();
		if (first) first.reject(reason);
		else failure = { reason };
		close().catch(() => undefined); // Do not replace the original failure with a close error.
	}
	function abort(): void {
		fail(new AbortError(undefined, { cause: signal.reason }));
	}
	function onchange(eventType: "rename" | "change", filename: string | Buffer | null): void {
		try {
			if (ignored !== undefined && filename !== null && ignored(
				typeof filename === "string" ? filename : filename.toString("utf-8")
			)) return;
			if (queued.length >= maxQueue) {
				if (overflow === "error") fail(codedError("ERR_FS_WATCH_QUEUE_OVERFLOW", `fs.watch queue exceeded ${maxQueue} events`));
				else process.emitWarning("fs.watch maxQueue exceeded");
				return;
			}
			const value: Change = { eventType, filename };
			const waiter = waiters.shift();
			if (waiter) waiter.resolve({ value, done: false });
			else queued.push(value);
		} catch (err) {
			fail(err);
		}
	}
	if (signal?.aborted) abort();
	else {
		watch = openWatch(path, options ?? {}, { event: onchange, error: fail });
		signal?.addEventListener("abort", abort, { once: true });
	}
	return {
		next(): Promise<Result> {
			if (failure) {
				const reason = failure.reason;
				failure = undefined;
				return Promise.reject(reason);
			}
			if (watch === undefined) return Promise.resolve(done());
			if (queued.length) return Promise.resolve({ value: queued.shift()!, done: false });
			const { promise, resolve, reject } = Promise.withResolvers<Result>();
			waiters.push({ resolve, reject });
			return promise;
		},
		async return(value?: Dynamic): Promise<Result> {
			failure = undefined;
			await close();
			return { value, done: true };
		},
		[Symbol.asyncIterator]() { return this; },
	};
}
