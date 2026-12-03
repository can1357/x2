// RUN: %tiers %s
// RUN: --jit=on --baseline=on %s
// RUN: --jit=on --baseline=off --jit-hotloop=3 --deopt-stress %s
// STDOUT-FILE: node_async_local_storage_run.mjs.out

// `AsyncLocalStorage.run`, `exit` and `getStore` in loops hot enough to be compiled with
// the calls inlined: nested and sibling stores, a callback that throws, stores carried
// across awaits and timers, and `enterWith`. The expected output is node's.
import { AsyncLocalStorage } from "node:async_hooks";
const a = new AsyncLocalStorage(), b = new AsyncLocalStorage();
const out = [];
let sum = 0;
function inner(i) { return (a.getStore()?.i ?? -1) + (b.getStore() ?? 0); }
function nested(i) { return b.run(i & 3, inner, i) + a.run({ i: -i }, inner, i) + inner(i); }
function thrower(i) { if (i % 97 === 0) throw new RangeError("t" + i); return inner(i); }
async function later(i) { await null; const s = a.getStore()?.i; await new Promise(r => setTimeout(r, 0)); return [s, a.getStore()?.i, b.getStore()].join("/"); }
const pending = [];
for (let i = 0; i < 5000; i++) {
  sum += a.run({ i }, nested, i);
  sum += a.getStore() === undefined ? 1 : 1000000;
  try { sum += a.run({ i: 7 }, thrower, i); } catch (e) { sum += e.message.length; if (a.getStore() !== undefined) sum += 1e9; }
  sum += a.exit(() => inner(i));
  if (i % 1000 === 0) pending.push(a.run({ i }, () => b.run("b" + i, later, i)));
  if (i % 1250 === 0) out.push(`${i} ${sum}`);
}
a.enterWith({ i: 42 });
out.push(inner(0), a.run({ i: 1 }, inner, 0), inner(0));
out.push(...await Promise.all(pending), `${sum} ${a.getStore()?.i}`);
console.log(out.join("\n"));
