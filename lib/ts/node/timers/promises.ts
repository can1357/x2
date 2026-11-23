// node:timers/promises — promise and async-iterator timers on the native loop timers,
// cancellable with an AbortSignal (Node.js lib/timers/promises.js).

import { AbortError, invalidArgType } from "internal:errors";
import { validateAbortSignal, validateBoolean, validateObject } from "internal:validators";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

interface TimerOptions {
	signal?: Dynamic;
	ref?: boolean;
}

const g = globalThis as Dynamic;
const nativeSetTimeout = g.setTimeout;
const nativeSetInterval = g.setInterval;
const nativeSetImmediate = g.setImmediate;
const nativeClearTimeout = g.clearTimeout;
const nativeClearImmediate = g.clearImmediate;

function abortError(signal: Dynamic): Error {
	return new AbortError(undefined, { cause: signal.reason });
}

/** Validated `{signal, ref}`; throws Node's argument errors. */
function timerOptions(options: unknown): { signal: Dynamic; ref: boolean } {
	validateObject(options, "options");
	const { signal, ref = true } = options as TimerOptions;
	validateAbortSignal(signal, "options.signal");
	validateBoolean(ref, "options.ref");
	return { signal, ref };
}

/** Resolves with `value` after `delay` ms. */
export function setTimeout<T = void>(delay?: number, value?: T, options: TimerOptions = {}): Promise<T> {
	let signal: Dynamic;
	let ref: boolean;
	try {
		if (delay !== undefined && typeof delay !== "number") throw invalidArgType("delay", "number", delay);
		({ signal, ref } = timerOptions(options));
	} catch (err) {
		return Promise.reject(err);
	}
	if (signal?.aborted) return Promise.reject(abortError(signal));
	const { promise, resolve, reject } = Promise.withResolvers<T>();
	const onAbort = () => {
		nativeClearTimeout(timer);
		reject(abortError(signal));
	};
	const timer = nativeSetTimeout(() => {
		signal?.removeEventListener("abort", onAbort);
		resolve(value as T);
	}, delay);
	if (!ref) timer.unref();
	signal?.addEventListener("abort", onAbort, { once: true });
	return promise;
}

/** Resolves with `value` from the check phase of the loop. */
export function setImmediate<T = void>(value?: T, options: TimerOptions = {}): Promise<T> {
	let signal: Dynamic;
	let ref: boolean;
	try {
		({ signal, ref } = timerOptions(options));
	} catch (err) {
		return Promise.reject(err);
	}
	if (signal?.aborted) return Promise.reject(abortError(signal));
	const { promise, resolve, reject } = Promise.withResolvers<T>();
	const onAbort = () => {
		nativeClearImmediate(immediate);
		reject(abortError(signal));
	};
	const immediate = nativeSetImmediate(() => {
		signal?.removeEventListener("abort", onAbort);
		resolve(value as T);
	});
	if (!ref) immediate.unref();
	signal?.addEventListener("abort", onAbort, { once: true });
	return promise;
}

/** Yields `value` every `delay` ms; ticks that fire while the consumer is busy are queued. */
export async function* setInterval<T = void>(delay?: number, value?: T, options: TimerOptions = {}): AsyncGenerator<T> {
	if (delay !== undefined && typeof delay !== "number") throw invalidArgType("delay", "number", delay);
	const { signal, ref } = timerOptions(options);
	if (signal?.aborted) throw abortError(signal);
	let pending = 0;
	let wake: (() => void) | null = null;
	let aborted = false;
	const timer = nativeSetInterval(() => {
		pending++;
		const w = wake;
		wake = null;
		w?.();
	}, delay);
	if (!ref) timer.unref();
	const onAbort = () => {
		// An iterator abandoned at a `yield` never reaches `finally`; stop ticking now.
		nativeClearTimeout(timer);
		aborted = true;
		const w = wake;
		wake = null;
		w?.();
	};
	signal?.addEventListener("abort", onAbort, { once: true });
	try {
		for (;;) {
			if (aborted) throw abortError(signal);
			if (pending === 0) {
				const { promise, resolve } = Promise.withResolvers<void>();
				wake = resolve;
				await promise;
				continue;
			}
			pending--;
			yield value as T;
		}
	} finally {
		nativeClearTimeout(timer);
		signal?.removeEventListener("abort", onAbort);
	}
}

/** The scheduling API (`scheduler.wait`, `scheduler.yield`). */
class Scheduler {
	/** Resolves after `delay` ms. */
	wait(delay: number, options?: TimerOptions): Promise<void> {
		return setTimeout(delay, undefined, options);
	}

	/** Yields to the loop: resolves from the next check phase. */
	yield(): Promise<void> {
		return setImmediate();
	}
}

export const scheduler = new Scheduler();

export default { setTimeout, setImmediate, setInterval, scheduler };
