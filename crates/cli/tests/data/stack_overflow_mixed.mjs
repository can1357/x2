// RUN: --jit=off --baseline=off %s
// RUN: --jit=off --baseline=always %s
// RUN: --jit=on --baseline=off %s
// RUN: %s
// STDOUT: true RangeError Maximum call stack size exceeded.
// STDOUT: false RecursionError maximum recursion depth exceeded
// STDOUT: 42
// STDERR: empty.out
import { at_limit, leaf } from "./stack_overflow_bridge.py";

for (const callback of [() => 42, leaf]) {
  try { at_limit(callback); } catch (e) {
    console.log(e instanceof RangeError, e.name, e.message);
  }
}
console.log(leaf());
