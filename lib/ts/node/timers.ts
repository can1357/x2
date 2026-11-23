// node:timers — the native loop timers (`setTimeout` & co. are the same functions as the
// globals; they return Node `Timeout`/`Immediate` handles) and `timers/promises`.

import timersPromises from "node:timers/promises";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const g = globalThis as Dynamic;

export const setTimeout = g.setTimeout;
export const clearTimeout = g.clearTimeout;
export const setImmediate = g.setImmediate;
export const clearImmediate = g.clearImmediate;
export const setInterval = g.setInterval;
export const clearInterval = g.clearInterval;
export const promises = timersPromises;

export default { setTimeout, clearTimeout, setImmediate, clearImmediate, setInterval, clearInterval, promises };
