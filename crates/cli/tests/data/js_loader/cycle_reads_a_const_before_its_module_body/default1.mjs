// RUN: %s
// UNSET: NODE_ENV
import { early } from "./default2.mjs";
const N = 7;
export default function read() { return N; }
// STDOUT: default ReferenceError 7
console.log("default", early, read());
