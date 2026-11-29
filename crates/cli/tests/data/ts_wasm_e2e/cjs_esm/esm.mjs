// RUN: %tiers %s

import cjs, { first, fromB } from "./a.js";
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
// STDOUT: true true 42 true undefined
console.log(cjs.first, first, fromB, require("./a.js") === cjs, typeof module);
