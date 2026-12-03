// RUN: %tiers %s
// RUN: --gc-stress %s
// RUN: --jit-stress %s
// RUN: --deopt-stress %s
// STDOUT-FILE: props.bun.out
// `name`, `length`, `prototype` and expandos of arrows, methods, classes, bound functions,
// generators and async functions, however the function object stores them.
"use strict";
const show = (label, f) => {
  const d = (k) => {
    const p = Object.getOwnPropertyDescriptor(f, k);
    return p ? `${String(p.value)}:${+p.writable}${+p.enumerable}${+p.configurable}` : "-";
  };
  console.log(label, d("name"), d("length"), typeof f.prototype, Object.getOwnPropertyNames(f).sort().join(","), Object.keys(f).join(","));
};
const arrow = (a, b) => a + b;
function plain(a, b = 2, ...rest) { return a + b + rest.length; }
const obj = { method(x) { return x * 2; }, get acc() { return 1; }, ["comp" + 1]() {}, anon: () => {}, [Symbol.iterator]() {} };
class Klass { constructor(v) { this.v = v; } get() { return this.v; } static make(v) { return new Klass(v); } #p() {} static s = () => 1; f = () => this.v; }
class Sub extends Klass { get() { return super.get() + 1; } }
function* gen() { yield 1; }
async function later() { return 3; }
async function* agen() {}
const bound = plain.bind(null, 1);
const rebound = bound.bind(null, 2);
const cases = { arrow, plain, method: obj.method, acc: Object.getOwnPropertyDescriptor(obj, "acc").get, comp: obj.comp1, anon: obj.anon,
  iter: obj[Symbol.iterator], Klass, Sub, proto: Klass.prototype.get, stat: Klass.make, field: new Klass(4).f, sfield: Klass.s,
  gen, later, agen, bound, rebound, boundKlass: Klass.bind(null), fnexpr: function () {}, named: function inner() {} };
for (const [label, f] of Object.entries(cases)) show(label, f);

// Renames and expandos, on fresh closures of one code: each function keeps its own.
const make = (i) => () => i;
const fs = Array.from({ length: 6 }, (_, i) => make(i));
Object.defineProperty(fs[1], "name", { value: "one" });
Object.defineProperty(fs[2], "name", { value: "two", writable: true });
fs[2].name = "deux";
Object.defineProperty(fs[3], "length", { value: 7 });
fs[4].extra = 1;
try { fs[4].name = "ignored"; } catch (e) { console.log(e.constructor.name); }
delete fs[5].name;
for (const f of fs) console.log(f.name, f.length, Object.keys(f).join(","), f(), Object.getOwnPropertyNames(f).join(","));
console.log(fs.map((f) => f.hasOwnProperty("name")).join(","));

// Thousands of renamed closures, kept and dropped.
let kept = [];
for (let round = 0; round < 4; round++) {
  const batch = [];
  for (let i = 0; i < 3000; i++) {
    const f = make(i);
    if (i % 3 === 0) Object.defineProperty(f, "name", { value: "n" + i });
    if (i % 5 === 0) f.tag = i;
    batch.push(f);
  }
  let ok = 0;
  for (let i = 0; i < batch.length; i++) {
    const f = batch[i];
    if (f.name === (i % 3 === 0 ? "n" + i : "") && f.tag === (i % 5 === 0 ? i : undefined) && f() === i) ok++;
  }
  kept = batch.filter((_, i) => i % 97 === 0);
  console.log(round, ok, kept.length, kept[3].name, kept[3]());
}

// Methods named at run time and class members.
const key = "dyn";
const o2 = { [key]() { return 1; }, [key + "2"]: function () {}, [key + "3"]: () => {}, [key + "4"]: class {} };
console.log(Object.keys(o2).map((k) => o2[k].name).join(","));
class Named { static [key]() {} [key + "m"]() {} static #priv() {} static name2 = Named.#priv.name; }
console.log(Named.name2, Named.name, Named.length, new Klass(3).get.name);
Klass.prototype.get.note = "n"; Klass.make.count = 2; Klass.extra = () => {};
console.log(new Sub(1).get(), Klass.prototype.get.note, Klass.make.count, Object.keys(Klass).join(","));

// `prototype` of constructors and generators; `toString` and `call`/`apply`/`bind`.
function Ctor(x) { this.x = x; }
Ctor.prototype.twice = function () { return this.x * 2; };
console.log(new Ctor(4).twice(), Ctor.prototype.constructor === Ctor, Object.getPrototypeOf(gen.prototype) === Object.getPrototypeOf(function* () {}.prototype));
const P = {}; Ctor.prototype = P;
console.log(Object.getPrototypeOf(new Ctor(1)) === P, arrow.call(null, 1, 2), plain.apply(null, [1]), bound(5), rebound(), bound.name, rebound.name, bound.length);
console.log(Object.getPrototypeOf(arrow) === Function.prototype, typeof arrow.toString());
Object.setPrototypeOf(fs[0], { inherited: 9 });
console.log(fs[0].inherited, fs[0](), Object.isExtensible(Object.preventExtensions(fs[1])), Object.isFrozen(Object.freeze(fs[2])), fs[2].name);
