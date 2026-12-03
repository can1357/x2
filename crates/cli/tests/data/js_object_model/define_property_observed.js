// RUN: %s
// RUN: --jit=off %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// An allocation observer armed around a hot `Object.defineProperty` loop sees every object
// the define makes, attributed to the line that made it, whether or not the loop is
// compiled: the call's trace body declines while an observer is armed.

import { disable, enable } from "py:gc";
import { start, stop, _get_traces } from "py:_tracemalloc";

function check(ok, message) { if (!ok) throw new Error(message); }
const proto = { p: 1 };
function scoped(i) {
  const o = Object.create(proto);
  Object.defineProperty(o, "ui", { value: i, enumerable: true, configurable: true });
  return o;
}
function hot(n) {
  let sum = 0;
  for (let i = 0; i < n; i++) {
    const o = scoped(i);
    sum += o.ui + o.p;
  }
  return sum;
}
function accessors(n) {
  let sum = 0;
  for (let i = 0; i < n; i++) {
    const o = { a: i };
    Object.defineProperty(o, "twice", { get() { return this.a * 2; }, enumerable: true, configurable: true });
    sum += o.twice;
  }
  return sum;
}
// Warm both sites, so the default tier has their traces installed.
check(hot(3000) === 4501500, "warm data");
check(accessors(3000) === 8997000, "warm accessor");

const N = 300;
disable();
start(8);
const observed = hot(N);
const dataTraces = _get_traces();
stop();
start(8);
const observedAccessors = accessors(N);
const accessorTraces = _get_traces();
stop();
enable();
check(observed === 45150 && observedAccessors === 89700, "values under observation");
// The object, the descriptor literal, and what the define allocates for the object's own
// table and descriptor record: at least four blocks an iteration, none collected.
check(dataTraces.length >= 4 * N, `data define allocations observed: ${dataTraces.length}`);
// The object, the getter closure, the descriptor literal: at least three an iteration.
check(accessorTraces.length >= 3 * N, `accessor define allocations observed: ${accessorTraces.length}`);
// What the define allocates is attributed to the line of the call (the frame the observer
// reads is the published one): the descriptor literal and the define's three blocks for
// data, and with the getter closure six for the accessor.
const DATA_LINE = 20, ACCESSOR_LINE = 35;
const at = (traces, line) => traces.filter((trace) => {
  const top = trace[2][0];
  return String(top[0]).endsWith("define_property_observed.js") && top[1] === line;
}).length;
check(at(dataTraces, DATA_LINE) >= 4 * N, `data define blocks at the call's line: ${at(dataTraces, DATA_LINE)}`);
check(at(accessorTraces, ACCESSOR_LINE) >= 6 * N, `accessor define blocks at the call's line: ${at(accessorTraces, ACCESSOR_LINE)}`);
check(hot(3000) === 4501500 && accessors(3000) === 8997000, "after observation");
console.log("ok");
