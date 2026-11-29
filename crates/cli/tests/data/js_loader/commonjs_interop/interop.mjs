// RUN: %s
// STDOUT: interop.out
// UNSET: NODE_ENV
import plain, * as plainNs from "./cjs-plain.cjs";
import esm, * as esmNs from "./cjs-esm.cjs";
import fn, { extra } from "./cjs-fn.cjs";
const j = (v) => JSON.stringify(v);
console.log(j(plain), j(Object.keys(plainNs)), plainNs.a, plainNs.default === plain);
console.log(esm, j(Object.keys(esmNs)), esmNs.named);
console.log(fn(), extra, typeof fn);
const required = require("./esm-dep.mjs");
console.log(j(Object.keys(required)), required.default, required.value, required.__esModule, required === await import("./esm-dep.mjs"));
console.log(require("./cjs-plain.cjs") === plain);
const dyn = await import("./cjs-esm.cjs");
console.log(dyn.default, dyn === esmNs);
