// RUN: %s
// RUN: --jit=off %s
// RUN: --jit=off --baseline=off %s
// RUN: --baseline=always %s
// RUN: --jit=on --jit-hotloop=4 %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// RUN: --baseline-stress %s
// RUN: --gc-stress %s
// RUN: --gc-verify %s
// STDOUT-FILE: defined_accessor_mutations.out
"use strict";
// Seeded mutation differential for accessors defined by Object.defineProperty and written
// in literals: several build sites, define steps of every kind mixed with ordinary
// mutations, reads at shared hot sites, GC pressure. The output is node's for the seed.
// With this seed a trace that builds the literal makes its getter closure before the
// getter's code has run, and a later trace inlines that getter and leaves inside it: the
// closure must be linked before a frame of it is restored.
const out = [];
const desc = o => Reflect.ownKeys(o).map(k => { const d = Object.getOwnPropertyDescriptor(o, k); return String(k) + ":" + ("value" in d ? "v" + (typeof d.value === "function" ? d.value.name : JSON.stringify(d.value)) : "g" + (d.get && d.get.name) + "s" + (d.set && d.set.name)) + (d.enumerable ? "e" : "") + (d.configurable ? "c" : "") + (d.writable ? "w" : ""); }).join("|");
let seed = Number(process.argv[2] ?? 102); const rnd = n => { seed = (seed * 1103515245 + 12345) & 0x7fffffff; return (seed >>> 8) % n; };
function gA() { return this.a + 1; } function gB() { return (this.b ?? 0) * 2; } function gC() { return 7; }
function sA(v) { this.a = v; } function sB(v) { this.b = v; }
const getters = [gA, gB, gC, undefined], setters = [sA, sB, undefined];
const names = ["a", "b", "g", "h", "w", "n", "z", "k0", "k1", "3", "10"];
const sym = Symbol.for("s");
const flagsets = [{ enumerable: true, configurable: true }, {}, { configurable: true }, { enumerable: true }, { enumerable: false, configurable: true }];
const makers = [
  i => ({ a: i, b: i & 3 }),
  i => { const o = {}; o.a = i; o.b = 1; return o; },
  i => ({ a: i, b: 2, g: "data", h: [i] }),
  i => { const o = { a: i, b: 1 }; Object.defineProperty(o, "g", { get: gA, enumerable: true, configurable: true }); return o; },
  i => { const o = { a: i, b: 1 }; Object.defineProperty(o, "g", { get: gA, set: sA, enumerable: true, configurable: true }); Object.defineProperty(o, "h", { get: gB, configurable: true }); return o; },
  i => ({ a: i, get g() { return this.a + 1; }, b: 3, set w(v) { this.a = v; } }),
  i => { const o = Object.create(null); o.a = i; o.b = 4; return o; },
  i => { const o = { a: i, b: 1, p0: 0, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5, p6: 6 }; Object.defineProperty(o, "g", { get: gA, enumerable: true, configurable: true }); return o; },
  i => ({ a: i, b: 1, p0: 0, p1: 1, p2: 2, p3: 3, p4: 4, p5: 5, p6: 6, p7: 7 }),
  i => { const o = Object.create(protoObj); o.a = i; return o; },
  i => Object.defineProperties({ a: i, b: 5 }, { g: { get: gA, enumerable: true, configurable: true }, w: { set: sB, enumerable: true, configurable: true }, z: { value: 1, writable: true, configurable: true } }),
];
const protoObj = { b: 9 };
Object.defineProperty(protoObj, "g", { get: gA, enumerable: true, configurable: true });
Object.defineProperty(protoObj, "h", { get: gB, set: sB, enumerable: true, configurable: true });
const defineAccessor = o => {
  const d = { ...flagsets[rnd(flagsets.length)] };
  const which = rnd(4);
  if (which !== 1) d.get = getters[rnd(getters.length)];
  if (which !== 0) d.set = setters[rnd(setters.length)];
  if (which === 3) { delete d.get; delete d.set; d.get = getters[rnd(3)]; }
  const name = rnd(12) === 0 ? sym : names[2 + rnd(names.length - 2)];
  if (rnd(3) === 0) Reflect.defineProperty(o, name, d); else Object.defineProperty(o, name, d);
};
const ops = [
  defineAccessor, defineAccessor, defineAccessor, defineAccessor,
  o => { Object.defineProperty(o, names[rnd(names.length)], { value: rnd(5), writable: rnd(2) === 0, enumerable: rnd(2) === 0, configurable: rnd(2) === 0 }); },
  o => { Object.defineProperty(o, names[rnd(names.length)], { enumerable: rnd(2) === 0 }); },
  o => { Object.defineProperty(o, names[rnd(names.length)], { configurable: false }); },
  o => { Object.defineProperties(o, { k0: { get: gC, enumerable: true, configurable: true }, k1: { get: gA, set: sA, configurable: true } }); },
  o => { delete o[names[rnd(names.length)]]; },
  o => { o[names[rnd(names.length)]] = rnd(9); },
  o => { o.h = 5; }, o => { o.w = 9; }, o => { delete o.g; }, o => { delete o.a; }, o => { o.n = 1; },
  o => { Object.freeze(o); }, o => { Object.seal(o); }, o => { Object.preventExtensions(o); },
  o => { Object.setPrototypeOf(o, rnd(2) ? protoObj : { p: 1 }); },
  o => { Object.assign(o, { b: 1, n2: 2 }); },
  o => { for (const k in o) if (k === "b") delete o[k]; },
  o => { o[sym] = 1; }, o => { o[3] = "idx"; },
  o => { for (let k = 0; k < 50; k++) o["x" + k] = k; },
  o => { const d = Object.getOwnPropertyDescriptors(o); Object.defineProperties(o, d); },
];
const num = v => typeof v === "number" && v === v ? v : typeof v === "string" ? v.length : 3;
const live = [];
let sum = 0;
const ROUNDS = Number(process.argv[3] ?? 1500);
for (let i = 0; i < ROUNDS; i++) {
  const o = makers[rnd(makers.length)](i);
  const steps = rnd(5);
  for (let s = 0; s < steps; s++) { try { ops[rnd(ops.length)](o); } catch (e) { sum += e.constructor.name.length; } }
  let g, h; try { g = o.g; h = o.h; } catch (e) { g = "E"; }
  sum += num(g) + num(h) + num(o.a) + num(o.b) + num(o.k0) + num(o.k1) + Object.keys(o).length;
  try { o.g = i & 15; o.w = 2; } catch (e) { sum += 1; }
  sum += num(o.g) + num(o.a) + Object.keys({ ...o }).length + JSON.stringify(o).length;
  let inKeys = ""; for (const k in o) inKeys += k; sum += inKeys.length;
  if (i % 5 === 0) live.push(o); if (live.length > 300) live.shift();
  if (i % 16 === 0) { for (const p of live) { sum += num(p.g) + num(p.h) + num(p.a); } }
  if (i % 300 === 0 || i === ROUNDS - 1) out.push(i + " " + desc(o) + " # " + JSON.stringify(o) + " # " + Object.keys(o).join());
}
for (const o of live) { sum += Object.keys(o).length + num(o.h) + num(o.g); out.length < 40 && out.push(desc(o)); }
console.log(out.join("\n")); console.log(sum);
