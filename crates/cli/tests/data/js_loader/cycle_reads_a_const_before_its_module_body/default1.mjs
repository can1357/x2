// RUN: %s
// STDOUT: default1.out
// UNSET: NODE_ENV
import { early } from "./default2.mjs";
const N = 7;
export default function read() { return N; }
console.log("default", early, read());
