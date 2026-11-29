// RUN: %s
// STDOUT: declared1.out
// UNSET: NODE_ENV
import { early } from "./declared2.mjs";
const N = 7;
export function read() { return N; }
console.log("declared", early, read());
