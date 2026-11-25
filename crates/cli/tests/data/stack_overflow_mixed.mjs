import { at_limit, leaf } from "./stack_overflow_bridge.py";

for (const callback of [() => 42, leaf]) {
  try { at_limit(callback); } catch (e) {
    console.log(e instanceof RangeError, e.name, e.message);
  }
}
console.log(leaf());
