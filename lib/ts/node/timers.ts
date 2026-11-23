// node:timers — the global timer functions and `timers/promises`. `setTimeout`, `setInterval`,
// `clearTimeout` and `clearInterval` are `internal:bun/test/timers`' fake-aware functions, which
// it installs as the globals; `setImmediate`/`clearImmediate` are the native loop's (Bun keeps
// them real under fake timers). All return Node `Timeout`/`Immediate` handles; the modules that
// create these functions give them their `util.promisify.custom` forms.

import timersPromises from "node:timers/promises";
import { clearInterval, clearTimeout, setInterval, setTimeout } from "internal:bun/test/timers";

/** A JS or Python value whose shape is only known at run time; x2 resolves every property access dynamically. */
// biome-ignore lint/suspicious/noExplicitAny: dynamic object-model boundary
type Dynamic = any;

const g = globalThis as Dynamic;

export const setImmediate = g.setImmediate;
export const clearImmediate = g.clearImmediate;
export const promises = timersPromises;

export { clearInterval, clearTimeout, setInterval, setTimeout };

export default { setTimeout, clearTimeout, setImmediate, clearImmediate, setInterval, clearInterval, promises };
