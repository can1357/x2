// RUN: --jit=on --jit-hotloop=3 %s

import { step, numbers, Counter } from "./helpers.py";
const it = new Map([[1, 2]]).keys();
Object.getPrototypeOf(it).next = function () { throw new Error("public next"); };
const gen = (function* () {})();
Object.getPrototypeOf(gen).next = function () { throw new Error("JS generator next"); };
if (step(it) !== 1 || [...numbers()].join() !== "7,8" || [...new Counter()].join() !== "1,2")
    throw new Error("crossed Python/JS iterator protocols");
// STDOUT: slots ok
console.log("slots ok");
