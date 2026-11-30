// RUN: %tiers %s
// RUN: --jit=on --jit-hotloop=4 --gc-verify %s
// A class keeps one record of private elements per receiver, with a slot per name: the
// static and instance names, outer and inner classes, a base and a derived class each
// resolve to their own slots, and a record never keeps its receiver alive.
const gc = globalThis.Bun ? () => Bun.gc(true) : (await import("py:gc")).collect;
const attempt = (f) => { try { return f(); } catch (e) { return e.constructor.name; } };

class Mixed {
  static #count = 0;
  #a = 1;
  static #label = "mixed";
  get #pair() { return this.#a * 100 + this.#b; }
  set #pair(v) { this.#a = v; }
  #b = 2;
  static #bump() { return ++Mixed.#count; }
  constructor() { Mixed.#bump(); }
  static check(o) { return [#a in o, #b in o, #pair in o, #count in o, #label in o, #bump in o].map(Number).join(""); }
  static info() { let total = 0; for (let i = 0; i < 40; i++) total += Mixed.#count; return `${Mixed.#label} ${total}`; }
  pair(v) { if (v !== undefined) this.#pair = v; return this.#pair; }
}
const mixed = [];
for (let i = 0; i < 50; i++) mixed.push(new Mixed());
let pairs = 0;
for (const m of mixed) pairs += m.pair();
for (let i = 0; i < mixed.length; i++) pairs += mixed[i].pair(i);
// STDOUT: mixed 2000 127700 111000 000111
console.log(Mixed.info(), pairs, Mixed.check(mixed[0]), Mixed.check(Mixed));

// An inner class's `#x` shadows the outer one and lives at another slot.
class Outer {
  #pad = "pad"; #x = "outer";
  probe() {
    class Inner {
      #x = "inner";
      static read(o) { return attempt(() => o.#x); }
    }
    return [Inner.read(this), Inner.read(new Inner()), this.#x, this.#pad].join(" ");
  }
}
// STDOUT: TypeError inner outer pad
console.log(new Outer().probe());

// A base and a derived class: one receiver, two records.
class Base { #v = "base"; base() { return this.#v; } }
class Derived extends Base { #v = "derived"; derived() { return this.#v; } }
const d = new Derived();
let joined = "";
for (let i = 0; i < 20; i++) joined = d.base() + "/" + d.derived();
// STDOUT: base/derived
console.log(joined);

// Initializers run in order: a later field is absent while an earlier one initializes.
class Order {
  #first = [#second in this, attempt(() => this.#second)].join(",");
  #second = 2;
  get() { return `${this.#first} ${this.#second}`; }
}
// STDOUT: false,TypeError 2
console.log(new Order().get());

// A record referring back to its receiver keeps neither alive. The conservative scan of the
// native stack can keep a receiver whose pointer a dead slot of a live frame still holds,
// depending on the build's frame layouts, so nearly all of many receivers must go.
class Cyclic { #self = this; #data = [1, 2, 3]; self() { return this.#self; } }
const refs = [];
(() => {
  for (let i = 0; i < 200; i++) {
    const c = new Cyclic();
    refs.push(new WeakRef(c));
    if (c.self() !== c) throw Error("self");
  }
})();
await new Promise((resolve) => setTimeout(resolve, 0));
gc();
// STDOUT: collected true
console.log("collected", refs.filter((ref) => ref.deref() === undefined).length >= 190);
