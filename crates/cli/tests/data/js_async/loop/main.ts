// RUN: %s
// STDOUT: number false true
// STDOUT: tick 5
// STDOUT: uncaught mt err
// STDOUT: promise job
// STDOUT: handler 3
// STDOUT: uncaught timer err
// STDOUT: later
// STDOUT: interval done
// STDOUT: idle
// EXIT: 3

import * as loop from "internal:loop";
loop.setUnhandledRejectionHandler((reason: any) => { console.log("handler", reason); return true; });
Promise.reject(3);
loop.setUncaughtHandler((e: any) => { console.log("uncaught", e.message); });
setTimeout(() => { throw new Error("timer err"); }, 1);
queueMicrotask(() => { throw new Error("mt err"); });
loop.nextTick((a: number) => console.log("tick", a), 5);
Promise.resolve().then(() => console.log("promise job"));
loop.onIdle(() => { console.log("idle"); });
loop.setExitCode(3);
loop.callLater(1, () => console.log("later"));
const h = setTimeout(() => console.log("never"), 1000);
h.unref();
let n = 0;
const iv = setInterval(() => { n++; if (n === 3) { clearInterval(iv); console.log("interval done"); } }, 1);
const id = setTimeout(() => console.log("cleared by id"), 2);
clearTimeout(+id);
const disposed = setTimeout(() => console.log("cleared by dispose"), 2);
(disposed as any)[Symbol.dispose]();
const immediate = setImmediate(() => console.log("cleared immediate"));
(immediate as any)[Symbol.dispose]();
console.log(typeof loop.now(), h.hasRef(), (id as any)[Symbol.toPrimitive]("number") === +id);
