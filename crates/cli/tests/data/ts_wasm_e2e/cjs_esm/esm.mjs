// RUN: %tiers %s
// STDOUT: esm.out

import cjs, { first, fromB } from "./a.js";
import { createRequire } from "node:module";
const require = createRequire(import.meta.url);
console.log(cjs.first, first, fromB, require("./a.js") === cjs, typeof module);
