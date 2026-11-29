// RUN: %s
// STDOUT: listed1.out
// UNSET: NODE_ENV
import { early } from "./listed2.mjs";
const N = 7;
function read() { return N; }
export { read };
console.log("listed", early, read());
