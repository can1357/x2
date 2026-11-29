// RUN: %s
// STDOUT: n2 body ReferenceError Cannot access 'late' before initialization.
// STDOUT: n1 body late
// STDOUT: ./amb-import.mjs SyntaxError Export named 'x' cannot be resolved due to ambiguous multiple bindings in module './c.mjs'.
// STDOUT: ./amb-reexport.mjs SyntaxError Cannot export 'x' multiple times in './c.mjs'
// STDOUT: ["y"] undefined
// STDOUT: undefined undefined
// STDOUT: side ran
// STDOUT: function
// UNSET: NODE_ENV
const rel = (v) => String(v).replaceAll(import.meta.dir, ".");
import "./n1.mjs";
for (const spec of ["./amb-import.mjs", "./amb-reexport.mjs"]) {
  try { await import(spec); console.log("loaded", spec); } catch (e) { console.log(spec, e.name, rel(e.message)); }
}
const c = await import("./c.mjs");
console.log(JSON.stringify(Object.keys(c)), c.x);
const { default: d } = await import("./du.mjs");
import du from "./du.mjs";
console.log(d, du);
await import("./empty-from.mjs");
console.log(typeof requ\u0069re);
