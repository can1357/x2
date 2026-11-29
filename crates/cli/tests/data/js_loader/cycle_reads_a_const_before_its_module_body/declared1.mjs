// RUN: %s
// UNSET: NODE_ENV
import { early } from "./declared2.mjs";
const N = 7;
export function read() { return N; }
// STDOUT: declared ReferenceError 7
console.log("declared", early, read());
