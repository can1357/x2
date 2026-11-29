// RUN: %s
// STDOUT: cyc.out
// UNSET: NODE_ENV
import "./c1.mjs";
const order = [];
globalThis.order = order;
await import("./t1.mjs");
console.log(globalThis.log.join(","));
