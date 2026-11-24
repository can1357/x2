// Async iteration over OS filesystem notifications. The native subscription buffers no JS
// values off-thread; its callback runs on the registering event loop.
import { Buffer } from "node:buffer";
import { basename } from "node:path";
import { AbortError, codedError, invalidArgType, invalidArgValue, uvException } from "internal:errors";
import { startWatch, stopWatch } from "internal:fs";
import { compileGlob, matchCompiledGlob } from "internal:fs/glob";
import { validateAbortSignal, validateBoolean, validateInteger, validateOneOf } from "internal:validators";

// biome-ignore lint/suspicious/noExplicitAny: native Python bytes, errors and public JS options are dynamic.
type Dynamic = any;
type Change = { eventType: "rename" | "change"; filename: string | Buffer };
type Result = IteratorResult<Change>;
type Waiter = { resolve: (result: Result) => void; reject: (reason: unknown) => void };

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

/** `path` has already been converted by node:fs's shared path validator. */
export function watchPath(path: string, options?: Dynamic): AsyncIterableIterator<Change> {
	if (typeof options === "string") options = { encoding: options };
	if (options != null && typeof options !== "object") throw invalidArgType("options", ["string", "Object"], options);
	const { persistent = true, recursive = false, encoding = "utf8", signal, maxQueue = 2048, overflow = "ignore", ignore } = options ?? {};
	validateBoolean(persistent, "options.persistent");
	validateBoolean(recursive, "options.recursive");
	validateInteger(maxQueue, "options.maxQueue");
	validateOneOf(overflow, "options.overflow", ["ignore", "error"]);
	validateAbortSignal(signal, "options.signal");
	if (encoding && encoding !== "buffer" && !Buffer.isEncoding(encoding)) throw invalidArgValue("encoding", encoding, "is invalid encoding");
	const ignored = ignoreMatcher(ignore);
	const queued: Change[] = [];
	const waiters: Waiter[] = [];
	let opening: Promise<number> | undefined;
	let closing: Promise<void> | undefined;
	let failure: { reason: unknown } | undefined;
	const done = (): Result => ({ value: undefined, done: true });

	function close(): Promise<void> {
		if (closing) return closing;
		// This can race registration, e.g. return() or abort() in the same JS turn as
		// watch(). Remove the eventual successful registration even in that case.
		closing = opening ? opening.then((id) => stopWatch(id), () => undefined) : Promise.resolve();
		signal?.removeEventListener("abort", abort);
		queued.length = 0;
		for (const waiter of waiters) waiter.resolve(done());
		waiters.length = 0;
		return closing;
	}
	function fail(reason: unknown): void {
		if (closing) return;
		const first = waiters.shift();
		if (first) first.reject(reason);
		else failure = { reason };
		close().catch(() => undefined); // Do not replace the original failure with a close error.
	}
	function abort(): void {
		fail(new AbortError(undefined, { cause: signal.reason }));
	}
	function osError(error: unknown): void {
		try {
			uvException(error, "watch", path);
		} catch (err) {
			(err as Dynamic).filename = path;
			fail(err);
		}
	}
	function onchange(event: Dynamic): void {
		if (closing) return;
		if (event[0] === 0) return osError(event[1]);
		try {
			const bytes = event[1];
			const utf8 = !encoding || encoding === "utf8" || encoding === "utf-8";
			const buffer = encoding === "buffer";
			const text = utf8 || (buffer && ignored) ? bytes.decode("utf-8", "replace") :
				buffer ? undefined : new Buffer(bytes).toString(encoding);
			if (ignored?.(text) || closing) return;
			if (queued.length >= maxQueue) {
				if (overflow === "error") fail(codedError("ERR_FS_WATCH_QUEUE_OVERFLOW", `fs.watch queue exceeded ${maxQueue} events`));
				else process.emitWarning("fs.watch maxQueue exceeded");
				return;
			}
			const filename = buffer ? new Buffer(bytes) : text;
			const value: Change = { eventType: event[0] === 1 ? "rename" : "change", filename };
			const waiter = waiters.shift();
			if (waiter) waiter.resolve({ value, done: false });
			else queued.push(value);
		} catch (err) {
			fail(err);
		}
	}
	if (signal?.aborted) abort();
	else {
		opening = startWatch(path, recursive, persistent, onchange);
		signal?.addEventListener("abort", abort, { once: true });
		opening!.catch(osError);
	}
	return {
		next(): Promise<Result> {
			if (failure) {
				const reason = failure.reason;
				failure = undefined;
				return Promise.reject(reason);
			}
			if (closing) return Promise.resolve(done());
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
