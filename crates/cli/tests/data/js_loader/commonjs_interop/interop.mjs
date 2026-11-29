// RUN: %s
// UNSET: NODE_ENV
import plain, * as plainNs from "./cjs-plain.cjs";
import esm, * as esmNs from "./cjs-esm.cjs";
import fn, { extra } from "./cjs-fn.cjs";
const j = (v) => JSON.stringify(v);
// STDOUT: {"a":1,"default":"ignored"} ["a","b","default"] 1 true
console.log(j(plain), j(Object.keys(plainNs)), plainNs.a, plainNs.default === plain);
// STDOUT: dflt ["default","named"] n
console.log(esm, j(Object.keys(esmNs)), esmNs.named);
// STDOUT: called 3 function
console.log(fn(), extra, typeof fn);
const required = require("./esm-dep.mjs");
// STDOUT: ["default","value"] esm default 7 true true
console.log(j(Object.keys(required)), required.default, required.value, required.__esModule, required === await import("./esm-dep.mjs"));
// STDOUT: true
console.log(require("./cjs-plain.cjs") === plain);
const dyn = await import("./cjs-esm.cjs");
// STDOUT: dflt true
console.log(dyn.default, dyn === esmNs);
