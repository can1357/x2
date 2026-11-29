// RUN: %s
// STDOUT: c2 body a ["a","late","Symbol(Symbol.toStringTag)"]
// STDOUT: ReferenceError Cannot access 'late' before initialization.
// STDOUT: c1 body b a
// STDOUT: t2 start,t2 end,t1 start,t1 end
// UNSET: NODE_ENV
import "./c1.mjs";
const order = [];
globalThis.order = order;
await import("./t1.mjs");
console.log(globalThis.log.join(","));
