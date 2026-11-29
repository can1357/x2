// RUN: %s
// UNSET: NODE_ENV
import { early } from "./listed2.mjs";
const N = 7;
function read() { return N; }
export { read };
// STDOUT: listed ReferenceError 7
console.log("listed", early, read());
